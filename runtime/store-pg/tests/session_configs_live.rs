use api::{
    AgentConfig, AgentProfileInput, ModelConfig, ProfileId, SessionEnvironment, SessionProfile,
};
use harness::{
    CoreAgentCodec, CoreAgentEvent, CoreAgentLifecycleEvent, SubmissionId,
    UncommittedCoreAgentEvent,
    session::{EventSeq, SessionId},
    storage::*,
};
use profiles::{
    NewSessionConfig, ProfileError, ProfileFollowers, ProfileStore, SessionConfigError,
    SessionConfigStore, SessionSource, WantedRevisions,
};
use sqlx::postgres::PgPoolOptions;
use store_pg::{AccessFilter, PgStore, PgStoreConfig, changes::ChangeKind};
use uuid::Uuid;

async fn store() -> PgStore {
    let url = std::env::var("LIGHTSPEED_TEST_POSTGRES_URL")
        .expect("source scripts/dev/env.sh; PostgreSQL is required");
    let pool = PgPoolOptions::new()
        .max_connections(5)
        .connect(&url)
        .await
        .expect("connect PostgreSQL");
    PgStore::migrate(&pool).await.expect("migrate");
    let store = PgStore::new(pool, PgStoreConfig::new(Uuid::new_v4()));
    store.ensure_universe().await.unwrap();
    store
}

/// Deleting the universe also shows that nothing refers to a profile that goes with it.
async fn cleanup(store: &PgStore) {
    store_pg::delete_universe(store.pool(), store.config().universe_id)
        .await
        .unwrap();
    store.pool().close().await;
}

fn create(id: &str) -> CreateSession {
    CreateSession {
        session_id: SessionId::new(id),
        display_name: None,
        display_name_source: None,
        metadata: Default::default(),
        origin: None,
        delete_after_close_ms: None,
        created_at_ms: 1,
    }
}

fn model() -> ModelConfig {
    ModelConfig {
        provider_id: "openai".into(),
        api_kind: "openai:responses".into(),
        model: "start".into(),
    }
}

fn environment(environment_id: Option<&str>, directory: Option<&str>) -> SessionEnvironment {
    SessionEnvironment {
        environment_id: environment_id.map(str::to_owned),
        directory: directory.map(str::to_owned),
    }
}

fn follow(profile: &str) -> SessionSource {
    SessionSource::Profile {
        profile_id: ProfileId::new(profile),
        revision: None,
    }
}

fn pinned(profile: &str, revision: u64) -> SessionSource {
    SessionSource::Profile {
        profile_id: ProfileId::new(profile),
        revision: Some(revision),
    }
}

fn new_config(source: SessionSource) -> NewSessionConfig {
    NewSessionConfig {
        source,
        environment: None,
        model: model(),
    }
}

async fn save_profile(store: &PgStore, id: &str, instructions: &str) -> u64 {
    let profile = AgentProfileInput {
        profile_id: ProfileId::new(id),
        display_name: Some(instructions.to_owned()),
        description: None,
        document: Default::default(),
    };
    store
        .put_agent_profile(profile, None, 1)
        .await
        .unwrap()
        .profile
        .revision
}

async fn start(store: &PgStore, id: &str, config: NewSessionConfig) -> SessionId {
    store
        .create_session_with_config(create(id), SessionEngine::Core, Some(config))
        .await
        .unwrap()
        .session_id
}

async fn wanted(store: &PgStore, id: &SessionId) -> (u64, Option<u64>) {
    let wanted = store.wanted_revisions(id).await.unwrap().unwrap();
    (wanted.config_revision, wanted.profile_revision)
}

async fn close(store: &PgStore, id: &SessionId) {
    let closed = CoreAgentCodec
        .encode_uncommitted(&UncommittedCoreAgentEvent {
            observed_at_ms: 2,
            joins: Default::default(),
            event: CoreAgentEvent::Lifecycle(CoreAgentLifecycleEvent::Closed),
        })
        .unwrap();
    store
        .append(AppendSessionEvents {
            session_id: id.clone(),
            expected_head: store.head(id).await.unwrap(),
            events: vec![closed],
        })
        .await
        .unwrap();
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local PostgreSQL"]
async fn a_session_and_its_config_are_created_together() {
    let pg = store().await;
    save_profile(&pg, "coder", "One").await;
    let config = NewSessionConfig {
        environment: Some(environment(None, Some("shop"))),
        ..new_config(pinned("coder", 1))
    };
    let id = start(&pg, "with-profile", config.clone()).await;
    let stored = pg.read_session_config(&id).await.unwrap().unwrap();
    assert_eq!(stored.source, config.source);
    assert_eq!(stored.environment, config.environment);
    assert_eq!(stored.model, model());
    assert_eq!((stored.revision, stored.updated_at_ms), (1, 1));

    // A repeated start changes nothing.
    let repeated = pg
        .create_session_with_config(
            create("with-profile"),
            SessionEngine::Core,
            Some(new_config(follow("coder"))),
        )
        .await;
    assert!(matches!(
        repeated,
        Err(SessionStoreError::SessionAlreadyExists { .. })
    ));
    assert_eq!(pg.read_session_config(&id).await.unwrap().unwrap(), stored);

    // Without the configuration, there is no session either.
    pg.create_session_with_config(
        create("broken"),
        SessionEngine::Core,
        Some(new_config(pinned("coder", 7))),
    )
    .await
    .expect_err("the profile has no such revision");
    assert!(
        pg.load_session(&SessionId::new("broken"))
            .await
            .unwrap()
            .is_none()
    );

    // An external agent has no configuration.
    let external = SessionId::new("external");
    pg.create_session_with_config(create("external"), SessionEngine::External, None)
        .await
        .unwrap();
    assert_eq!(pg.read_session_config(&external).await.unwrap(), None);
    assert_eq!(pg.wanted_revisions(&external).await.unwrap(), None);
    assert!(matches!(
        pg.put_session_environment(&external, None, None, 2).await,
        Err(SessionConfigError::NotFound { .. })
    ));
    cleanup(&pg).await;
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local PostgreSQL"]
async fn a_child_gets_its_config_once() {
    let pg = store().await;
    save_profile(&pg, "coder", "One").await;
    let parent = start(&pg, "parent", new_config(follow("coder"))).await;
    let child = CreateSession {
        origin: Some(SessionOrigin {
            kind: SessionOriginKind::Subagent,
            parent_session_id: parent.clone(),
            parent_run_id: 1,
            root_session_id: parent,
            depth: 1,
            invocation_id: "call".into(),
            agent: SubagentOriginAgent::Profile {
                profile_id: "coder".into(),
                profile_revision: 1,
            },
            limits: Default::default(),
        }),
        ..create("child")
    };
    let reserve = async |execution: &str, existing, config| {
        pg.reserve_subagent_assignment_with_config(
            execution,
            &SubmissionId::new(execution),
            child.clone(),
            SessionEngine::Core,
            existing,
            Some(new_config(config)),
        )
        .await
        .unwrap()
    };
    let id = reserve("first", false, pinned("coder", 1)).await.session_id;
    reserve("second", true, follow("coder")).await;
    let stored = pg.read_session_config(&id).await.unwrap().unwrap();
    assert_eq!(stored.source, pinned("coder", 1));
    cleanup(&pg).await;
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local PostgreSQL"]
async fn only_a_change_gets_a_new_revision() {
    let pg = store().await;
    save_profile(&pg, "coder", "One").await;
    let id = start(&pg, "session", new_config(follow("coder"))).await;
    let mut feed = pg
        .changes()
        .subscribe(pg.config().universe_id, ChangeKind::Session, "session");
    let session_revision = async || pg.load_session(&id).await.unwrap().unwrap().revision;
    let at_start = session_revision().await;

    let same = pg
        .put_session_source(&id, follow("coder"), None, Some(1), 2)
        .await
        .unwrap();
    assert_eq!((same.revision, same.updated_at_ms), (1, 1));
    assert_eq!(session_revision().await, at_start);
    assert!(!feed.has_changed().unwrap());

    let machine = Some(environment(Some("build"), Some("shop")));
    let moved = pg
        .put_session_environment(&id, machine.clone(), Some(1), 3)
        .await
        .unwrap();
    assert_eq!((moved.revision, moved.updated_at_ms), (2, 3));
    assert_eq!(moved.source, follow("coder"));
    assert_eq!(session_revision().await, at_start + 1);
    assert!(feed.has_changed().unwrap());
    feed.changed().await.unwrap();

    // The environment stays, whatever else is chosen for the session.
    let own = SessionSource::config(AgentConfig {
        instructions: Some("Mine.".into()),
        ..Default::default()
    });
    let changed = pg
        .put_session_source(&id, own.clone(), None, None, 4)
        .await
        .unwrap();
    assert_eq!(changed.revision, 3);
    assert_eq!(changed.source, own);
    assert_eq!(changed.environment, machine);
    assert_eq!(changed.model, model());
    assert_eq!(pg.read_session_config(&id).await.unwrap().unwrap(), changed);

    // Whoever read an older one is told, also if nothing would change.
    assert_eq!(
        pg.put_session_source(&id, own.clone(), None, Some(2), 5)
            .await,
        Err(SessionConfigError::RevisionConflict {
            session_id: id.clone(),
            expected: 2,
            actual: 3,
        })
    );
    let cleared = pg
        .put_session_environment(&id, None, Some(3), 6)
        .await
        .unwrap();
    assert_eq!((cleared.revision, cleared.environment), (4, None));

    close(&pg, &id).await;
    assert!(matches!(
        pg.put_session_source(&id, follow("coder"), None, None, 7)
            .await,
        Err(SessionConfigError::Closed { .. })
    ));
    assert!(matches!(
        pg.put_session_source(&SessionId::new("unknown"), own, None, None, 7)
            .await,
        Err(SessionConfigError::NotFound { .. })
    ));
    cleanup(&pg).await;
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local PostgreSQL"]
async fn wanted_revisions_move_only_with_what_the_session_uses() {
    let pg = store().await;
    save_profile(&pg, "coder", "One").await;
    let following = start(&pg, "following", new_config(follow("coder"))).await;
    let staying = start(&pg, "staying", new_config(pinned("coder", 1))).await;
    let own = start(
        &pg,
        "own",
        new_config(SessionSource::config(AgentConfig::default())),
    )
    .await;
    assert_eq!(
        pg.wanted_revisions(&following).await.unwrap(),
        Some(WantedRevisions {
            config_revision: 1,
            profile_id: Some(ProfileId::new("coder")),
            profile_revision: Some(1),
        })
    );
    assert_eq!(
        pg.wanted_revisions(&own).await.unwrap(),
        Some(WantedRevisions {
            config_revision: 1,
            profile_id: None,
            profile_revision: None,
        })
    );

    assert_eq!(save_profile(&pg, "coder", "Two").await, 2);
    assert_eq!(wanted(&pg, &following).await, (1, Some(2)));
    assert_eq!(wanted(&pg, &staying).await, (1, Some(1)));

    // A deleted profile stays as it was for its sessions, and no other can take it.
    let coder = ProfileId::new("coder");
    pg.delete_agent_profile(&coder, 3).await.unwrap();
    assert_eq!(wanted(&pg, &following).await, (1, Some(2)));
    pg.read_agent_profile_revision(&coder, 2).await.unwrap();
    for revision in [None, Some(1), Some(2)] {
        let result = pg
            .read_session_profile(&SessionProfile {
                profile_id: coder.clone(),
                revision,
                follow: false,
            })
            .await;
        assert!(matches!(result, Err(ProfileError::NotFound { .. })));
    }
    // If it comes back, its followers take the new revision.
    assert_eq!(save_profile(&pg, "coder", "Three").await, 3);
    assert_eq!(wanted(&pg, &following).await, (1, Some(3)));
    let earlier = SessionProfile {
        profile_id: coder.clone(),
        revision: Some(1),
        follow: false,
    };
    let read = pg.read_session_profile(&earlier).await.unwrap();
    assert_eq!(read.revision, 1);
    assert_eq!(SessionSource::profile(&earlier, &read), pinned("coder", 1));
    cleanup(&pg).await;
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local PostgreSQL"]
async fn followers_and_lists_know_who_uses_a_profile() {
    let pg = store().await;
    let (coder, other) = (ProfileId::new("coder"), ProfileId::new("other"));
    save_profile(&pg, "coder", "One").await;
    save_profile(&pg, "other", "One").await;
    let with_environment = |environment| NewSessionConfig {
        environment: Some(environment),
        ..new_config(follow("coder"))
    };
    start(&pg, "plain", new_config(follow("coder"))).await;
    start(
        &pg,
        "directory",
        with_environment(environment(None, Some("shop"))),
    )
    .await;
    start(
        &pg,
        "machine",
        with_environment(environment(Some("own"), None)),
    )
    .await;
    start(&pg, "pinned", new_config(pinned("coder", 1))).await;
    start(&pg, "other", new_config(follow("other"))).await;
    start(
        &pg,
        "own",
        new_config(SessionSource::config(AgentConfig::default())),
    )
    .await;
    let closed = start(&pg, "closed", new_config(follow("coder"))).await;
    close(&pg, &closed).await;

    assert_eq!(
        pg.count_followers(&coder).await.unwrap(),
        ProfileFollowers {
            sessions: 3,
            on_profile_machine: 2,
        }
    );
    assert_eq!(
        pg.count_followers(&ProfileId::new("unknown"))
            .await
            .unwrap(),
        ProfileFollowers::default()
    );

    let list = async |request: ListSessions, profile: Option<&ProfileId>| {
        let request = ListSessions {
            limit: 100,
            ..request
        };
        let mut sessions = pg
            .list_sessions_for(request, &AccessFilter::default(), profile)
            .await
            .unwrap()
            .sessions
            .into_iter()
            .map(|listed| (listed.record.session_id.to_string(), listed.profile))
            .collect::<Vec<_>>();
        sessions.sort_by(|left, right| left.0.cmp(&right.0));
        sessions
    };
    let ids = |sessions: Vec<(String, Option<SessionProfile>)>| {
        sessions.into_iter().map(|(id, _)| id).collect::<Vec<_>>()
    };
    assert_eq!(
        ids(list(Default::default(), Some(&coder)).await),
        ["closed", "directory", "machine", "pinned", "plain"]
    );
    assert_eq!(
        list(Default::default(), Some(&other)).await,
        [(
            "other".to_owned(),
            Some(SessionProfile {
                profile_id: other.clone(),
                revision: None,
                follow: true,
            })
        )]
    );
    let all = list(Default::default(), None).await;
    let shown = |id: &str| all.iter().find(|(other, _)| other == id).unwrap().1.clone();
    assert_eq!(all.len(), 7);
    assert_eq!(shown("own"), None);
    assert_eq!(
        shown("pinned"),
        Some(SessionProfile {
            profile_id: coder.clone(),
            revision: Some(1),
            follow: false,
        })
    );

    // Together with both kinds of metadata filters, whose values are bound before it.
    for id in ["plain", "other"] {
        let metadata = [("team", "a"), ("tag", "x")]
            .map(|(key, value)| (key.to_owned(), value.to_owned()))
            .into();
        pg.set_session_metadata(&SessionId::new(id), metadata)
            .await
            .unwrap();
    }
    for filter in [
        vec![("team", "a")],
        vec![("tag", "")],
        vec![("team", "a"), ("tag", "")],
    ] {
        let request = ListSessions {
            metadata: filter
                .into_iter()
                .map(|(key, value)| (key.to_owned(), value.to_owned()))
                .collect(),
            closed: Some(false),
            ..Default::default()
        };
        assert_eq!(ids(list(request, Some(&coder)).await), ["plain"]);
    }
    let changed = pg
        .session_summaries_by_ids(&["plain".to_owned()])
        .await
        .unwrap();
    assert_eq!(changed[0].profile.as_ref().unwrap().profile_id, coder);
    cleanup(&pg).await;
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local PostgreSQL"]
async fn a_copy_starts_with_the_config_of_its_source() {
    let pg = store().await;
    save_profile(&pg, "coder", "One").await;
    let source = start(&pg, "source", new_config(follow("coder"))).await;
    pg.put_session_environment(&source, Some(environment(Some("build"), None)), None, 2)
        .await
        .unwrap();
    let expected = pg.read_session_config(&source).await.unwrap();
    pg.create_forked_session(CreateForkedSession {
        source_session_id: source.clone(),
        session_id: SessionId::new("fork"),
        source_seq: EventSeq::new(0),
        created_at_ms: 3,
    })
    .await
    .unwrap();
    pg.create_cloned_session(CreateClonedSession {
        source_session_id: source.clone(),
        session_id: SessionId::new("clone"),
        created_at_ms: 3,
        opening_events: Vec::new(),
    })
    .await
    .unwrap();
    // Each has a row of its own from then on.
    pg.put_session_environment(&source, None, None, 4)
        .await
        .unwrap();
    for id in ["fork", "clone"] {
        assert_eq!(
            pg.read_session_config(&SessionId::new(id)).await.unwrap(),
            expected
        );
    }
    cleanup(&pg).await;
}
