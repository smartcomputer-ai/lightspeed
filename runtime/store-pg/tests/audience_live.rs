//! Session and bot access facts against an isolated schema. Never loads .env.
use std::{panic::AssertUnwindSafe, str::FromStr};

use api::{Attribution, ResourceRef, Visibility};
use futures_util::FutureExt as _;
use harness::storage::{
    AppendSessionEvents, CreateSession, ListSessions, SessionActivity, SessionOrigin,
    SessionOriginKind, SessionStore as _, UncommittedStoredEvent,
};
use harness::{CoreAgentCodec, CoreAgentEvent, SessionId, SubagentLimits};
use sqlx::{
    Executor as _,
    postgres::{PgConnectOptions, PgPoolOptions},
};
use store_pg::{AccessFilter, PgAccessStore, PgStore, PgStoreConfig};
use uuid::Uuid;

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires explicitly approved LIGHTSPEED_TEST_POSTGRES_URL; creates an isolated schema"]
async fn sessions_record_their_creator_and_children_follow_their_root() {
    let url =
        std::env::var("LIGHTSPEED_TEST_POSTGRES_URL").expect("explicit test Postgres URL required");
    let admin = PgPoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await
        .unwrap();
    let schema = format!("lightspeed_audience_test_{}", Uuid::new_v4().simple());
    admin
        .execute(sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "CREATE SCHEMA \"{schema}\""
        ))))
        .await
        .unwrap();
    let options = PgConnectOptions::from_str(&url)
        .unwrap()
        .options([("search_path", schema.as_str())]);
    let pool = PgPoolOptions::new()
        .max_connections(4)
        .connect_with(options)
        .await
        .unwrap();
    let outcome = AssertUnwindSafe(exercise(&pool)).catch_unwind().await;
    pool.close().await;
    admin
        .execute(sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "DROP SCHEMA \"{schema}\" CASCADE"
        ))))
        .await
        .unwrap();
    admin.close().await;
    if let Err(panic) = outcome {
        std::panic::resume_unwind(panic);
    }
}

async fn create(store: &PgStore, id: &str, parent: Option<&str>) {
    store
        .create_session(CreateSession {
            session_id: SessionId::new(id),
            display_name: None,
            display_name_source: None,
            metadata: Default::default(),
            origin: parent.map(|parent| SessionOrigin {
                kind: SessionOriginKind::Subagent,
                parent_session_id: SessionId::new(parent),
                parent_run_id: 1,
                root_session_id: SessionId::new(parent),
                depth: 1,
                invocation_id: format!("call-{id}"),
                agent: harness::storage::SubagentOriginAgent::Profile {
                    profile_id: "child".into(),
                    profile_revision: 1,
                },
                limits: SubagentLimits::default(),
            }),
            delete_after_close_ms: None,
            created_at_ms: 1,
        })
        .await
        .unwrap();
}

async fn listed(store: &PgStore, filter: AccessFilter) -> Vec<String> {
    listed_where(store, filter, ListSessions::default()).await
}

async fn listed_where(store: &PgStore, filter: AccessFilter, request: ListSessions) -> Vec<String> {
    let mut ids: Vec<String> = store
        .list_sessions_for(
            ListSessions {
                limit: 100,
                ..request
            },
            &filter,
            None,
        )
        .await
        .unwrap()
        .sessions
        .into_iter()
        .map(|listed| listed.record.session_id.as_str().to_owned())
        .collect();
    ids.sort();
    ids
}

async fn exercise(pool: &sqlx::PgPool) {
    PgStore::migrate(pool).await.unwrap();
    let universe = Uuid::new_v4();
    let sessions = PgStore::new(pool.clone(), PgStoreConfig::new(universe));
    sessions.ensure_universe().await.unwrap();
    let store = PgAccessStore::new(pool.clone());
    let alice = Attribution::Actor { id: "alice".into() };
    let bob = Attribution::Actor { id: "bob".into() };

    // A root not yet stamped reads as unshared and created by no one.
    create(&sessions, "draft", None).await;
    let access = store
        .session_access(universe, "draft")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(access.audience.visibility, Visibility::Restricted);
    assert_eq!(access.audience.created_by, None);
    // The first stamp wins; a retry keeps it.
    store
        .stamp_session(universe, "draft", &alice, Some(Visibility::Restricted))
        .await
        .unwrap();
    store
        .stamp_session(universe, "draft", &bob, Some(Visibility::Universe))
        .await
        .unwrap();
    let access = store
        .session_access(universe, "draft")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(access.audience.visibility, Visibility::Restricted);
    assert_eq!(access.audience.created_by, Some(alice.clone()));
    assert_eq!(access.root, ResourceRef::Session("draft".into()));

    // A delegated child reads its root and names its parent.
    create(&sessions, "agent_child", Some("draft")).await;
    let child = store
        .session_access(universe, "agent_child")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(child.root, ResourceRef::Session("draft".into()));
    assert_eq!(child.parent.as_deref(), Some("draft"));
    assert_eq!(child.audience.created_by, Some(alice.clone()));

    // Bob's shared session and a bot's session.
    create(&sessions, "bob-shared", None).await;
    store
        .stamp_session(universe, "bob-shared", &bob, Some(Visibility::Universe))
        .await
        .unwrap();
    create(&sessions, "bot:v1:helper:main", None).await;
    let controller = Attribution::Internal {
        component: "controller".into(),
        cause: "test".into(),
    };
    store
        .stamp_bot_session(universe, "bot:v1:helper:main", &controller, "helper")
        .await
        .unwrap();
    store
        .stamp_bot_session(universe, "bot:v1:helper:main", &controller, "other")
        .await
        .unwrap();
    let bot_session = store
        .session_access(universe, "bot:v1:helper:main")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(bot_session.root, ResourceRef::Bot("helper".into()));
    assert_eq!(bot_session.audience.visibility, Visibility::Universe);

    // Filters apply to each session's root.
    let everything = listed(&sessions, AccessFilter::default()).await;
    assert_eq!(everything.len(), 4);
    assert_eq!(
        listed(
            &sessions,
            AccessFilter {
                visible_to: Some("bob".into()),
                ..Default::default()
            }
        )
        .await,
        vec!["bob-shared", "bot:v1:helper:main"]
    );
    // Internal work sees shared work and its own root.
    assert_eq!(
        listed(
            &sessions,
            AccessFilter {
                within_root: Some(ResourceRef::Session("draft".into())),
                ..Default::default()
            }
        )
        .await,
        everything
    );
    assert_eq!(
        listed(
            &sessions,
            AccessFilter {
                within_root: Some(ResourceRef::Bot("helper".into())),
                ..Default::default()
            }
        )
        .await,
        vec!["bob-shared", "bot:v1:helper:main"]
    );

    // Lifecycle-controlled work can be left out of a list or listed alone, and trees
    // listed by their roots; sub-agents follow their root either way.
    create(&sessions, "bot-child", Some("bot:v1:helper:main")).await;
    let child = store
        .session_access(universe, "bot-child")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(child.root, ResourceRef::Bot("helper".into()));
    assert_eq!(child.audience.visibility, Visibility::Universe);
    assert_eq!(child.audience.created_by, Some(controller));
    sqlx::query(
        "UPDATE sessions SET lifecycle_controlled = true WHERE session_id = 'bot:v1:helper:main'",
    )
    .execute(pool)
    .await
    .unwrap();
    let lineage = |request: ListSessions| {
        let sessions = sessions.clone();
        async move { listed_where(&sessions, AccessFilter::default(), request).await }
    };
    let ids = |ids: &[&str]| ids.iter().map(|id| SessionId::new(*id)).collect::<Vec<_>>();
    assert_eq!(
        lineage(ListSessions {
            lifecycle_controlled: Some(false),
            ..Default::default()
        })
        .await,
        vec!["agent_child", "bob-shared", "draft"]
    );
    assert_eq!(
        lineage(ListSessions {
            lifecycle_controlled: Some(true),
            ..Default::default()
        })
        .await,
        vec!["bot-child", "bot:v1:helper:main"]
    );
    assert_eq!(
        lineage(ListSessions {
            trees: ids(&["bot:v1:helper:main", "draft"]),
            ..Default::default()
        })
        .await,
        vec!["agent_child", "bot-child", "bot:v1:helper:main", "draft"]
    );
    assert_eq!(
        lineage(ListSessions {
            trees: ids(&["draft"]),
            subagent: Some(true),
            ..Default::default()
        })
        .await,
        vec!["agent_child"]
    );
    assert_eq!(
        lineage(ListSessions {
            subagent: Some(false),
            ..Default::default()
        })
        .await,
        vec!["bob-shared", "bot:v1:helper:main", "draft"]
    );
    assert_eq!(
        lineage(ListSessions {
            parent: Some(SessionId::new("bot:v1:helper:main")),
            ..Default::default()
        })
        .await,
        vec!["bot-child"]
    );
    sqlx::query(
        "UPDATE sessions SET lifecycle_status = 'closed', closed_at_seq = 1, closed_at_ms = 1
         WHERE session_id = 'bob-shared'",
    )
    .execute(pool)
    .await
    .unwrap();
    assert_eq!(
        lineage(ListSessions {
            closed: Some(true),
            ..Default::default()
        })
        .await,
        vec!["bob-shared"]
    );
    assert_eq!(
        lineage(ListSessions {
            closed: Some(false),
            subagent: Some(false),
            ..Default::default()
        })
        .await,
        vec!["bot:v1:helper:main", "draft"]
    );
    sqlx::query(
        "UPDATE sessions SET lifecycle_status = 'new', closed_at_seq = NULL, closed_at_ms = NULL
         WHERE session_id = 'bob-shared'",
    )
    .execute(pool)
    .await
    .unwrap();

    // The row keeps what a session is doing now, for lists.
    harness::storage::BlobStore::put_bytes(&sessions, b"{}".to_vec())
        .await
        .expect("store the approval's arguments");
    let append = |kinds: &'static [&'static str]| {
        let sessions = sessions.clone();
        async move {
            let id = SessionId::new("bob-shared");
            let head = sessions.load_session(&id).await.unwrap().unwrap().head;
            sessions
                .append(AppendSessionEvents {
                    session_id: id.clone(),
                    expected_head: head,
                    events: kinds
                        .iter()
                        .map(|kind| UncommittedStoredEvent {
                            observed_at_ms: 5,
                            joins: Default::default(),
                            event: CoreAgentCodec
                                .encode_event(&activity_event(kind))
                                .expect("encode event"),
                        })
                        .collect(),
                })
                .await
                .unwrap();
            sessions.load_session(&id).await.unwrap().unwrap().activity
        }
    };
    assert_eq!(
        append(&[harness::event_kind::RUN_STARTED]).await,
        SessionActivity::Working
    );
    assert_eq!(
        append(&[
            harness::event_kind::INTERACTION_REQUESTED,
            harness::event_kind::INTERACTION_RUN_PARKED
        ])
        .await,
        SessionActivity::Waiting
    );
    assert_eq!(
        append(&[
            harness::event_kind::INTERACTION_RESPONDED,
            harness::event_kind::RUN_COMPLETED
        ])
        .await,
        SessionActivity::Idle
    );

    // Sharing is one way and only for root sessions; children follow.
    assert!(!store.share_session(universe, "agent_child").await.unwrap());
    assert!(
        !store
            .share_session(universe, "bot:v1:helper:main")
            .await
            .unwrap()
    );
    assert!(store.share_session(universe, "draft").await.unwrap());
    assert!(!store.share_session(universe, "draft").await.unwrap());
    assert_eq!(
        store
            .session_access(universe, "agent_child")
            .await
            .unwrap()
            .unwrap()
            .audience
            .visibility,
        Visibility::Universe
    );
    assert!(
        store
            .session_access(universe, "missing")
            .await
            .unwrap()
            .is_none()
    );

    // Unsharing moves a shared root back, and its children with it; a bot's
    // session and a delegated child stay as they are.
    assert!(
        !store
            .unshare_session(universe, "agent_child")
            .await
            .unwrap()
    );
    assert!(
        !store
            .unshare_session(universe, "bot:v1:helper:main")
            .await
            .unwrap()
    );
    assert!(store.unshare_session(universe, "draft").await.unwrap());
    assert!(!store.unshare_session(universe, "draft").await.unwrap());
    for session in ["draft", "agent_child"] {
        assert_eq!(
            store
                .session_access(universe, session)
                .await
                .unwrap()
                .unwrap()
                .audience
                .visibility,
            Visibility::Restricted
        );
    }
    assert_eq!(
        store
            .session_access(universe, "bot:v1:helper:main")
            .await
            .unwrap()
            .unwrap()
            .audience
            .visibility,
        Visibility::Universe
    );
    // It can be shared again.
    assert!(store.share_session(universe, "draft").await.unwrap());
}

fn activity_event(kind: &str) -> CoreAgentEvent {
    use harness::{InteractionEvent, RunEvent, RunId, event_kind};
    let run_id = RunId::new(1);
    match kind {
        event_kind::RUN_STARTED => CoreAgentEvent::Run(RunEvent::Started { run_id }),
        event_kind::RUN_COMPLETED => CoreAgentEvent::Run(RunEvent::Completed {
            run_id,
            output: None,
        }),
        event_kind::INTERACTION_REQUESTED => {
            CoreAgentEvent::Interaction(InteractionEvent::Requested {
                interaction: harness::InteractionRequest {
                    interaction_id: harness::InteractionId::new("interaction_1"),
                    run_id,
                    kind: harness::InteractionKind::Approval,
                    fields: Vec::new(),
                    subject: harness::InteractionSubject::McpToolCall {
                        server_id: "server".to_owned(),
                        server_label: "server".to_owned(),
                        tool_name: "tool".to_owned(),
                        arguments_ref: harness::BlobRef::from_bytes(b"{}"),
                    },
                    continuation: harness::InteractionContinuation::ProviderMcp {
                        provider_request_id: "request".to_owned(),
                    },
                },
            })
        }
        event_kind::INTERACTION_RUN_PARKED => {
            CoreAgentEvent::Interaction(InteractionEvent::RunParked { run_id })
        }
        event_kind::INTERACTION_RESPONDED => {
            CoreAgentEvent::Interaction(InteractionEvent::Responded {
                interaction_id: harness::InteractionId::new("interaction_1"),
                run_id,
                action: harness::InteractionAction::Accept,
                values: Default::default(),
                note: None,
                responded_by: None,
            })
        }
        other => panic!("no fixture for event kind {other}"),
    }
}
