use std::{path::PathBuf, sync::Arc};

use credentials::{
    CreateCredentialRecord, CreateOAuthClientRecord, CredentialId, CredentialProviderKind,
    CredentialRefreshLock, CredentialRegistryError, CredentialStatus, CredentialStore,
    CredentialTokenRefresh, ListCredentials, OAuthClientId, OAuthClientStore, PutSecretRecord,
    SECRET_KIND_STATIC_TOKEN, SecretId, SecretStore, SecretValue, TokenEndpointAuthMethod,
};
use environment_protocol::{ids::ProviderTargetId, routes::DataRouteBase};
use environments::{
    BeginCloseEnvironment, CreateEnvironment, CreateExternalEnvironment, DaemonBuild,
    EnvironmentCloseReason, EnvironmentEndpoint, EnvironmentId, EnvironmentProviderBindingStore,
    EnvironmentProviderId, EnvironmentProviderStore, EnvironmentProvisionRequestId,
    EnvironmentRegistryError, EnvironmentState, EnvironmentStore, EnvironmentTemplateId,
    FinishCloseEnvironment, ListEnvironments, ProviderCredentialChange, PutEnvironmentProvider,
    PutEnvironmentProviderBinding,
};
use harness::{
    BlobRef, ContentRef, ContextEntryInput, ContextEntryKind, ContextMessageRole, CoreAgentCodec,
    CoreAgentEvent, CoreAgentJoins, CoreAgentLifecycleEvent, EnvironmentEvent, RunEvent, RunId,
    SteeringId, UncommittedCoreAgentEvent, event_kind,
    session::{EventSeq, SessionId, SessionPosition, UncommittedStoredEvent},
    storage::{
        AdvanceSessionCheckpoint, AppendSessionEvents, BlobEdge, BlobGraphStore, BlobStore,
        CreateClonedSession, CreateForkedSession, CreateSession, DeleteClosedSessions,
        ListSessions, ReadRunRecordEntries, ReadSessionEventRange, ReadSessionEvents,
        SessionCheckpoint, SessionOrigin, SessionOriginKind, SessionStore, SessionStoreError,
        ensure_harness_blobs, harness_blob_refs,
    },
};
use mcp::{
    ListMcpServers, McpApprovalPolicy, McpRegistryError, McpRegistryStore, McpServerAuthPolicy,
    McpServerId, McpServerStatus, PutMcpServerRecord, RemoteMcpTransport,
};
use object_store::{ObjectStore, aws::AmazonS3Builder};
use profiles::{ProfileError, ProfileStore};
use sqlx::{PgPool, Row, postgres::PgPoolOptions};
use store_pg::{PgStore, PgStoreConfig, SecretsMasterKey};
use tokio::sync::OnceCell;
use uuid::Uuid;
use vfs::{
    CommitWorkspace, CreateVfsWorkspaceRecord, EditedTree, NewRevision, RevisionAuthor,
    VfsCatalogError, VfsSnapshotRecord, VfsSnapshotSource, VfsSnapshotStore, VfsTotals,
    VfsWorkspaceId, VfsWorkspaceStore,
};

static MIGRATED: OnceCell<()> = OnceCell::const_new();

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local PostgreSQL"]
async fn pg_live_reusable_assignments_share_one_root_concurrency_limit() {
    use harness::storage::{DisplayNameSource, SessionEngine, SessionOriginLimit};

    let store = live_store("subagent-assignments", 64).await;
    let root = SessionId::new("parent");
    let mut child = CreateSession {
        metadata: Default::default(),
        session_id: root.clone(),
        display_name: None,
        display_name_source: None,
        origin: None,
        delete_after_close_ms: None,
        created_at_ms: 1,
    };
    store
        .create_session(child.clone())
        .await
        .expect("create parent");
    child.session_id = SessionId::new("reviewer");
    child.origin = Some(SessionOrigin {
        kind: SessionOriginKind::Subagent,
        parent_session_id: root.clone(),
        root_session_id: root.clone(),
        parent_run_id: 1,
        depth: 1,
        invocation_id: "spawn".into(),
        agent: harness::storage::SubagentOriginAgent::Profile {
            profile_id: "reviewer".into(),
            profile_revision: 1,
        },
        limits: harness::SubagentLimits {
            max_concurrent: 1,
            ..Default::default()
        },
    });
    for _ in 0..2 {
        store
            .reserve_subagent_assignment(
                "spawn",
                &harness::SubmissionId::new("subagent_run_spawn"),
                child.clone(),
                SessionEngine::Core,
                false,
            )
            .await
            .expect("retry fresh reservation");
    }
    for _ in 0..2 {
        assert_eq!(
            store
                .release_subagent_assignment("spawn", &root)
                .await
                .unwrap(),
            Some(child.session_id.clone())
        );
    }
    let late_run = CoreAgentEvent::Run(RunEvent::Accepted(harness::AcceptedRunEvent {
        run_id: RunId::new(1),
        submission_id: Some(harness::SubmissionId::new("subagent_run_spawn")),
        source: harness::RunSource::Input { input: vec![] },
        run_config: Default::default(),
        model_facts: Default::default(),
        prepare_at_start: false,
        config_revision: 0,
        notify_on_terminal: vec![],
        requested_by: None,
    }));
    let rejected = store
        .append(AppendSessionEvents {
            session_id: child.session_id.clone(),
            expected_head: None,
            events: vec![encoded_event(2, late_run)],
        })
        .await
        .expect_err("released assignment fences late run acceptance");
    assert!(matches!(
        rejected,
        SessionStoreError::SubagentAssignmentConflict { .. }
    ));
    assert!(rejected.is_data_rejection());
    assert_eq!(store.head(&child.session_id).await.unwrap(), None);
    let submit = async |execution: &str| {
        let mut child = child.clone();
        child.display_name = Some(execution.to_owned());
        child.display_name_source = Some(DisplayNameSource::Agent);
        store
            .reserve_subagent_assignment(
                execution,
                &harness::SubmissionId::new(execution),
                child,
                SessionEngine::Core,
                true,
            )
            .await
    };
    let (one, two) = tokio::join!(submit("one"), submit("two"));
    let (active, refused) = if one.is_ok() {
        ("one", two)
    } else {
        ("two", one)
    };
    assert!(matches!(
        refused,
        Err(SessionStoreError::OriginLimitExceeded {
            limit: SessionOriginLimit::MaxConcurrent,
            ..
        })
    ));
    let winner = store
        .load_session(&child.session_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(winner.display_name.as_deref(), Some(active));
    assert_eq!(winner.display_name_source, Some(DisplayNameSource::Agent));
    let user = store
        .set_session_display_name(
            &child.session_id,
            Some("User label".into()),
            Some(DisplayNameSource::User),
        )
        .await
        .unwrap();
    let replay = submit(active).await.unwrap();
    assert_eq!(replay.display_name, user.display_name);
    assert_eq!(replay.display_name_source, Some(DisplayNameSource::User));
    assert_eq!(replay.revision, user.revision);
    assert_eq!(
        store.subagent_assignment_child(active).await.unwrap(),
        Some(child.session_id.clone())
    );
    assert_eq!(
        store
            .release_subagent_assignment(active, &root)
            .await
            .unwrap(),
        Some(child.session_id.clone())
    );
    store
        .release_subagent_assignment("late", &root)
        .await
        .unwrap();
    assert!(matches!(
        submit("late").await,
        Err(SessionStoreError::SubagentAssignmentConflict { .. })
    ));
    assert!(matches!(
        submit(active).await,
        Err(SessionStoreError::SubagentAssignmentConflict { .. })
    ));
    // A failed label write must roll back the slot too.
    let mut invalid = child.clone();
    invalid.display_name = Some("bad\0label".into());
    invalid.display_name_source = Some(DisplayNameSource::Agent);
    assert!(matches!(
        store
            .reserve_subagent_assignment(
                "next",
                &harness::SubmissionId::new("next"),
                invalid,
                SessionEngine::Core,
                true
            )
            .await,
        Err(SessionStoreError::DataRejected { .. })
    ));
    assert_eq!(store.subagent_assignment_child("next").await.unwrap(), None);
    let preserved = store
        .reserve_subagent_assignment(
            "next",
            &harness::SubmissionId::new("next"),
            child.clone(),
            SessionEngine::Core,
            true,
        )
        .await
        .expect("idle child remains reusable");
    assert_eq!(preserved.display_name, user.display_name);
    assert_eq!(preserved.display_name_source, Some(DisplayNameSource::User));
    assert_eq!(preserved.revision, user.revision);
    store
        .release_subagent_assignment("next", &root)
        .await
        .unwrap();
    let other = CreateSession {
        session_id: SessionId::new("editor"),
        ..child.clone()
    };
    store
        .create_session(other.clone())
        .await
        .expect("idle child");
    let mut foreign = child.clone();
    foreign.origin.as_mut().unwrap().parent_session_id = other.session_id.clone();
    assert!(matches!(
        store
            .reserve_subagent_assignment(
                "foreign",
                &harness::SubmissionId::new("foreign"),
                foreign,
                SessionEngine::Core,
                true,
            )
            .await,
        Err(SessionStoreError::SubagentAssignmentConflict { .. })
    ));
    submit("while-idle")
        .await
        .expect("idle children consume no assignment capacity");
    store
        .release_subagent_assignment("while-idle", &root)
        .await
        .unwrap();
    store
        .reserve_subagent_assignment(
            "edit",
            &harness::SubmissionId::new("edit"),
            other.clone(),
            SessionEngine::Core,
            true,
        )
        .await
        .expect("first assignment to an existing child");
    store
        .release_subagent_assignment("edit", &root)
        .await
        .unwrap();
    assert_eq!(
        store.list_direct_child_ids(&root, None, 1).await.unwrap(),
        std::slice::from_ref(&other.session_id)
    );
    assert_eq!(
        store
            .list_direct_child_ids(&root, Some(&other.session_id), 1)
            .await
            .unwrap(),
        [child.session_id.clone()]
    );

    // Either admission commits first and the close traversal sees the child,
    // or closure wins and the transaction refuses admission.
    let mut contender = child.clone();
    contender.session_id = SessionId::new("racing-child");
    let close_submission = harness::SubmissionId::new("during-close");
    let (close, claim) = tokio::join!(
        store.append(AppendSessionEvents {
            session_id: root.clone(),
            expected_head: None,
            events: vec![closed_event(10)]
        }),
        store.reserve_subagent_assignment(
            "during-close",
            &close_submission,
            contender.clone(),
            SessionEngine::Core,
            false
        )
    );
    close.expect("close root");
    match claim {
        Ok(record) => assert!(
            store
                .list_direct_child_ids(&root, None, 10)
                .await
                .unwrap()
                .contains(&record.session_id)
        ),
        Err(SessionStoreError::SubagentAssignmentConflict { .. }) => (),
        other => panic!("unexpected admission result {other:?}"),
    }
    assert!(matches!(
        store.create_session(contender.clone()).await,
        Err(SessionStoreError::SubagentAssignmentConflict { .. })
    ));
    assert!(matches!(
        store
            .reserve_subagent_assignment(
                "during-close",
                &close_submission,
                contender,
                SessionEngine::Core,
                false
            )
            .await,
        Err(SessionStoreError::SubagentAssignmentConflict { .. })
    ));
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires local PostgreSQL"]
async fn pg_live_ended_work_frees_its_slot_without_its_execution() {
    use harness::storage::{SessionEngine, SessionOriginLimit};

    let store = live_store("subagent-slot-heal", 64).await;
    let root = SessionId::new("root");
    let spec = CreateSession {
        metadata: Default::default(),
        session_id: root.clone(),
        display_name: None,
        display_name_source: None,
        origin: None,
        delete_after_close_ms: None,
        created_at_ms: 1,
    };
    store
        .create_session(spec.clone())
        .await
        .expect("create root");
    let child = |id: &str| CreateSession {
        session_id: SessionId::new(id),
        origin: Some(SessionOrigin {
            kind: SessionOriginKind::Subagent,
            parent_session_id: root.clone(),
            root_session_id: root.clone(),
            parent_run_id: 1,
            depth: 1,
            invocation_id: id.into(),
            agent: harness::storage::SubagentOriginAgent::Profile {
                profile_id: "worker".into(),
                profile_revision: 1,
            },
            limits: harness::SubagentLimits {
                max_concurrent: 1,
                ..Default::default()
            },
        }),
        ..spec.clone()
    };
    let assign = async |execution: &str, spec: CreateSession| {
        store
            .reserve_subagent_assignment(
                execution,
                &harness::SubmissionId::new(format!("subagent_run_{execution}")),
                spec,
                SessionEngine::Core,
                false,
            )
            .await
    };
    let active = async |id: &str| {
        store
            .child_has_active_assignment(&SessionId::new(id))
            .await
            .unwrap()
    };

    // An execution terminated with its workflow never releases its slot.
    assign("orphaned", child("orphan"))
        .await
        .expect("first child");
    assert!(active("orphan").await);
    assert!(!active("next").await);
    assert!(matches!(
        assign("next", child("next")).await,
        Err(SessionStoreError::OriginLimitExceeded {
            limit: SessionOriginLimit::MaxConcurrent,
            ..
        })
    ));

    // Closing the child releases it.
    let append = async |session: &str, event: UncommittedStoredEvent| {
        let session_id = SessionId::new(session);
        store
            .append(AppendSessionEvents {
                expected_head: store.head(&session_id).await.unwrap(),
                session_id,
                events: vec![event],
            })
            .await
    };
    append("orphan", closed_event(10))
        .await
        .expect("close the orphaned child");
    assert!(!active("orphan").await);
    assign("next", child("next"))
        .await
        .expect("the closed child holds no slot");

    // So does the end of the run, and only of this run.
    let accepted = |run: u64, submission: &str| {
        encoded_event(
            11,
            CoreAgentEvent::Run(RunEvent::Accepted(harness::AcceptedRunEvent {
                run_id: RunId::new(run),
                submission_id: Some(harness::SubmissionId::new(submission)),
                source: harness::RunSource::Input { input: vec![] },
                run_config: Default::default(),
                model_facts: Default::default(),
                prepare_at_start: false,
                config_revision: 0,
                notify_on_terminal: vec![],
                requested_by: None,
            })),
        )
    };
    let ended = |run: u64| {
        encoded_event(
            12,
            CoreAgentEvent::Run(RunEvent::QueuedCancelled {
                run_id: RunId::new(run),
                requested_by: None,
            }),
        )
    };
    append("next", accepted(1, "user-run")).await.unwrap();
    append("next", accepted(2, "subagent_run_next"))
        .await
        .unwrap();
    assert!(matches!(
        append("next", accepted(3, "subagent_run_unknown")).await,
        Err(SessionStoreError::SubagentAssignmentConflict { .. })
    ));
    append("next", ended(1)).await.unwrap();
    assert!(active("next").await);
    append("next", ended(2)).await.unwrap();
    assert!(!active("next").await);

    // A retry of the start, or a late release, still finds the child.
    assign("next", child("next"))
        .await
        .expect("the work was accepted");
    assert_eq!(
        store.subagent_assignment_child("next").await.unwrap(),
        Some(SessionId::new("next"))
    );
    assert!(!active("next").await);
    assert_eq!(
        store
            .release_subagent_assignment("next", &root)
            .await
            .unwrap(),
        Some(SessionId::new("next"))
    );

    // A closed caller gives up what it has given. Both sides may close at once: the root
    // also touches the rows of its tree, so neither may wait for the other.
    assign("third", child("third"))
        .await
        .expect("the slot is free");
    let (closed_root, closed_child) = tokio::join!(
        append("root", closed_event(20)),
        append("third", closed_event(20))
    );
    closed_root.unwrap();
    closed_child.unwrap();
    assert!(!active("third").await);
    assert!(matches!(
        append("third", accepted(1, "subagent_run_third")).await,
        Err(SessionStoreError::SubagentAssignmentConflict { .. })
    ));
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Postgres + MinIO env"]
async fn pg_live_sessions_are_isolated_by_universe() {
    let left = live_store("sessions-left", 64).await;
    let right = live_store("sessions-right", 64).await;
    let session_id = SessionId::new("same-session");

    left.create_session(CreateSession {
        metadata: Default::default(),
        session_id: session_id.clone(),
        display_name: None,
        display_name_source: None,
        origin: None,
        delete_after_close_ms: None,
        created_at_ms: 1,
    })
    .await
    .expect("create left session");
    let appended = left
        .append(AppendSessionEvents {
            session_id: session_id.clone(),
            expected_head: None,
            events: vec![open_event(10), open_event(11)],
        })
        .await
        .expect("append left events");

    assert_eq!(
        appended.entries.last().map(|entry| entry.position.seq),
        Some(EventSeq::new(2))
    );
    assert!(
        right
            .load_session(&session_id)
            .await
            .expect("load right session")
            .is_none(),
        "same session id must not leak across universes"
    );

    right
        .create_session(CreateSession {
            metadata: Default::default(),
            session_id: session_id.clone(),
            display_name: None,
            display_name_source: None,
            origin: None,
            delete_after_close_ms: None,
            created_at_ms: 20,
        })
        .await
        .expect("create right session");
    let right_page = right
        .read_after(ReadSessionEvents {
            session_id,
            after: None,
            limit: 10,
        })
        .await
        .expect("read right events");
    assert!(right_page.entries.is_empty());
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Postgres + MinIO env"]
async fn pg_live_session_ranges_are_fenced_and_checkpoint_pointers_only_advance() {
    let store = live_store("session-checkpoints", 64).await;
    let session_id = SessionId::new("checkpoint-session");
    store
        .create_session(CreateSession {
            metadata: Default::default(),
            session_id: session_id.clone(),
            display_name: None,
            display_name_source: None,
            origin: None,
            delete_after_close_ms: None,
            created_at_ms: 1,
        })
        .await
        .expect("create checkpoint session");
    store
        .append(AppendSessionEvents {
            session_id: session_id.clone(),
            expected_head: None,
            events: (1..=5).map(open_event).collect(),
        })
        .await
        .expect("append checkpoint session events");

    let first = store
        .read_range(ReadSessionEventRange {
            session_id: session_id.clone(),
            after: EventSeq::new(1),
            through: EventSeq::new(4),
            limit: 2,
        })
        .await
        .expect("read first fenced range page");
    assert_eq!(
        first
            .entries
            .iter()
            .map(|entry| entry.position.seq.as_u64())
            .collect::<Vec<_>>(),
        vec![2, 3]
    );
    assert_eq!(first.next_after, Some(EventSeq::new(3)));
    assert!(!first.complete);

    let second = store
        .read_range(ReadSessionEventRange {
            session_id: session_id.clone(),
            after: first.next_after.expect("first range cursor"),
            through: EventSeq::new(4),
            limit: 2,
        })
        .await
        .expect("read second fenced range page");
    assert_eq!(
        second
            .entries
            .iter()
            .map(|entry| entry.position.seq.as_u64())
            .collect::<Vec<_>>(),
        vec![4]
    );
    assert!(second.complete);

    let newest_bytes = b"newest checkpoint".to_vec();
    let newest_ref = store
        .put_bytes(newest_bytes.clone())
        .await
        .expect("put newest checkpoint blob");
    let newest = SessionCheckpoint {
        session_id: session_id.clone(),
        through_seq: EventSeq::new(4),
        format_version: 1,
        state_ref: newest_ref.clone(),
        lineage_source_session_id: None,
        lineage_source_seq: None,
        byte_len: newest_bytes.len() as u64,
        created_at_ms: 20,
    };
    assert!(
        store
            .advance_checkpoint(AdvanceSessionCheckpoint {
                checkpoint: newest.clone(),
            })
            .await
            .expect("advance checkpoint")
    );

    let stale_bytes = b"stale checkpoint".to_vec();
    let stale_ref = store
        .put_bytes(stale_bytes.clone())
        .await
        .expect("put stale checkpoint blob");
    assert!(
        !store
            .advance_checkpoint(AdvanceSessionCheckpoint {
                checkpoint: SessionCheckpoint {
                    session_id: session_id.clone(),
                    through_seq: EventSeq::new(2),
                    format_version: 1,
                    state_ref: stale_ref,
                    lineage_source_session_id: None,
                    lineage_source_seq: None,
                    byte_len: stale_bytes.len() as u64,
                    created_at_ms: 30,
                },
            })
            .await
            .expect("reject stale checkpoint")
    );
    assert_eq!(
        store
            .load_checkpoint(&session_id)
            .await
            .expect("load checkpoint"),
        Some(newest.clone())
    );

    let repaired = SessionCheckpoint {
        format_version: newest.format_version + 1,
        ..newest
    };
    assert!(
        store
            .advance_checkpoint(AdvanceSessionCheckpoint {
                checkpoint: repaired.clone(),
            })
            .await
            .expect("replace a checkpoint of another format at the same sequence")
    );
    assert_eq!(
        store
            .load_checkpoint(&session_id)
            .await
            .expect("load repaired checkpoint"),
        Some(repaired)
    );
    delete_fixture_universe(&store).await;
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Postgres + MinIO env"]
async fn pg_live_session_list_pages_newest_first_and_rename_persists() {
    use harness::storage::{DisplayNameSource, ListSessions, SessionListCursor};

    let store = live_store("session-list", 64).await;
    let other = live_store("session-list-other", 64).await;
    other
        .create_session(CreateSession {
            metadata: Default::default(),
            session_id: SessionId::new("other-universe"),
            display_name: None,
            display_name_source: None,
            origin: None,
            delete_after_close_ms: None,
            created_at_ms: 999,
        })
        .await
        .expect("create other-universe session");

    for (name, created_at_ms) in [("list-a", 10), ("list-b", 20), ("list-c", 30)] {
        store
            .create_session(CreateSession {
                metadata: Default::default(),
                session_id: SessionId::new(name),
                display_name: Some(format!("Session {name}")),
                display_name_source: Some(DisplayNameSource::System),
                origin: None,
                delete_after_close_ms: None,
                created_at_ms,
            })
            .await
            .expect("create session");
    }
    // Activity on the oldest session moves it to the top of the list.
    store
        .append(AppendSessionEvents {
            session_id: SessionId::new("list-a"),
            expected_head: None,
            events: vec![open_event(40)],
        })
        .await
        .expect("append to list-a");

    let first = store
        .list_sessions(ListSessions {
            limit: 2,
            ..Default::default()
        })
        .await
        .expect("first page");
    assert_eq!(
        first
            .sessions
            .iter()
            .map(|record| record.session_id.as_str())
            .collect::<Vec<_>>(),
        vec!["list-a", "list-c"]
    );
    assert_eq!(
        first.sessions[0].display_name.as_deref(),
        Some("Session list-a")
    );
    let cursor: SessionListCursor = first.next_cursor.expect("more rows remain");

    let second = store
        .list_sessions(ListSessions {
            cursor: Some(cursor),
            limit: 2,
            ..Default::default()
        })
        .await
        .expect("second page");
    assert_eq!(
        second
            .sessions
            .iter()
            .map(|record| record.session_id.as_str())
            .collect::<Vec<_>>(),
        vec!["list-b"],
        "other universes must not leak into the page"
    );
    assert!(second.next_cursor.is_none());

    let original = &second.sessions[0];
    assert_eq!(
        original.display_name_source,
        Some(DisplayNameSource::System)
    );
    let chosen = store
        .set_session_display_name(
            &original.session_id,
            original.display_name.clone(),
            Some(DisplayNameSource::User),
        )
        .await
        .unwrap();
    assert_eq!(chosen.revision, original.revision + 1);
    assert_eq!(chosen.display_name_source, Some(DisplayNameSource::User));
    let renamed = store
        .set_session_display_name(
            &SessionId::new("list-b"),
            Some("Renamed".to_owned()),
            Some(DisplayNameSource::Agent),
        )
        .await
        .expect("rename session");
    assert_eq!(renamed.display_name_source, Some(DisplayNameSource::Agent));
    assert_eq!(renamed.display_name.as_deref(), Some("Renamed"));
    assert_eq!(
        renamed.updated_at_ms, 20,
        "rename must not count as session activity"
    );
    let cleared = store
        .set_session_display_name(
            &SessionId::new("list-b"),
            None,
            Some(DisplayNameSource::User),
        )
        .await
        .expect("clear display name");
    assert_eq!(cleared.display_name, None);
    assert_eq!(cleared.display_name_source, None);
    assert!(matches!(
        store
            .set_session_display_name(&SessionId::new("missing"), None, None)
            .await,
        Err(harness::storage::SessionStoreError::SessionNotFound { .. })
    ));
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Postgres + MinIO env"]
async fn pg_live_clone_copies_resources_and_links_sessions() {
    let store = live_store("session-graph-clone", 1024).await;
    let source_id = SessionId::new("source-session");
    let clone_id = SessionId::new("clone-session");
    let peer_id = SessionId::new("peer-session");
    for session_id in [&source_id, &peer_id] {
        store
            .create_session(CreateSession {
                metadata: Default::default(),
                session_id: session_id.clone(),
                display_name: None,
                display_name_source: None,
                origin: None,
                delete_after_close_ms: None,
                created_at_ms: 1,
            })
            .await
            .expect("create session");
    }
    store
        .append(AppendSessionEvents {
            session_id: source_id.clone(),
            expected_head: None,
            events: vec![open_event(10), open_event(11)],
        })
        .await
        .expect("append source events");

    let snapshot_ref = store
        .put_bytes(b"snapshot manifest".to_vec())
        .await
        .expect("put snapshot");
    store
        .record_snapshot(VfsSnapshotRecord {
            snapshot_ref: snapshot_ref.clone(),
            source: VfsSnapshotSource::new("inline").with_subject("seed"),
            display_name: Some("Seed".to_owned()),
            created_at_ms: 12,
        })
        .await
        .expect("record snapshot");
    let workspace_id = VfsWorkspaceId::new("workspace-graph");
    store
        .create_workspace(CreateVfsWorkspaceRecord {
            workspace_id: workspace_id.clone(),
            display_name: None,
            base_snapshot_ref: Some(snapshot_ref.clone()),
            head_snapshot_ref: snapshot_ref.clone(),
            head_totals: VfsTotals::default(),
            author: RevisionAuthor::System,
            created_at_ms: 13,
        })
        .await
        .expect("create workspace");
    let clone = store
        .create_cloned_session(CreateClonedSession {
            source_session_id: source_id.clone(),
            session_id: clone_id.clone(),
            created_at_ms: 20,
            opening_events: vec![open_event(21)],
        })
        .await
        .expect("clone session");
    assert_eq!(clone.source_session_id, Some(source_id.clone()));
    assert_eq!(clone.source_seq, None);
    assert_eq!(
        clone.head.as_ref().map(|head| head.seq),
        Some(EventSeq::new(1))
    );

    let workspace_count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM vfs_workspaces WHERE universe_id = $1")
            .bind(store.config().universe_id)
            .fetch_one(store.pool())
            .await
            .expect("count workspaces");
    assert_eq!(workspace_count, 1);
    // A child inherits the root lineage and its maximum depth.
    let limits = harness::SubagentLimits {
        max_depth: 1,
        max_concurrent: 1,
        run_timeout_ms: Some(1_000),
    };
    let origin = |invocation: &str, depth: u32| SessionOrigin {
        kind: SessionOriginKind::Subagent,
        parent_session_id: peer_id.clone(),
        parent_run_id: 1,
        root_session_id: peer_id.clone(),
        depth,
        invocation_id: invocation.to_owned(),
        agent: harness::storage::SubagentOriginAgent::Profile {
            profile_id: "reviewer".to_owned(),
            profile_revision: 3,
        },
        limits,
    };
    let child = store
        .create_session(CreateSession {
            metadata: Default::default(),
            session_id: SessionId::new("child-1"),
            display_name: Some("reviewer: first".to_owned()),
            display_name_source: None,
            origin: Some(origin("inv-1", 1)),
            delete_after_close_ms: None,
            created_at_ms: 40,
        })
        .await
        .expect("create child with origin");
    assert_eq!(child.origin, Some(origin("inv-1", 1)));
    assert_eq!(
        store
            .load_session(&SessionId::new("child-1"))
            .await
            .expect("load child")
            .and_then(|record| record.origin),
        Some(origin("inv-1", 1))
    );
    let listed = store
        .list_sessions(ListSessions {
            limit: 10,
            trees: vec![peer_id.clone()],
            subagent: Some(true),
            ..Default::default()
        })
        .await
        .expect("list by root");
    assert_eq!(
        listed
            .sessions
            .iter()
            .map(|record| record.session_id.clone())
            .collect::<Vec<_>>(),
        vec![SessionId::new("child-1")]
    );
    let retried = store
        .create_session(CreateSession {
            metadata: Default::default(),
            session_id: SessionId::new("child-1"),
            display_name: None,
            display_name_source: None,
            origin: Some(origin("inv-1", 1)),
            delete_after_close_ms: None,
            created_at_ms: 41,
        })
        .await
        .expect_err("retry of an existing child");
    assert!(matches!(
        retried,
        SessionStoreError::SessionAlreadyExists { .. }
    ));
    // max_depth = 1: depth 2 is refused before any counting.
    let too_deep = store
        .create_session(CreateSession {
            metadata: Default::default(),
            session_id: SessionId::new("child-3"),
            display_name: None,
            display_name_source: None,
            origin: Some(origin("inv-3", 2)),
            delete_after_close_ms: None,
            created_at_ms: 42,
        })
        .await
        .expect_err("depth beyond the limit is refused");
    assert!(matches!(
        too_deep,
        SessionStoreError::OriginLimitExceeded {
            limit: harness::storage::SessionOriginLimit::MaxDepth,
            ..
        }
    ));
    // Discarding an unopened session releases its identity.
    assert!(
        store
            .discard_unopened_session(&SessionId::new("child-1"))
            .await
            .expect("discard the reservation")
    );
    assert_eq!(
        store
            .load_session(&SessionId::new("child-1"))
            .await
            .expect("load"),
        None
    );
    store
        .create_session(CreateSession {
            metadata: Default::default(),
            session_id: SessionId::new("child-2"),
            display_name: None,
            display_name_source: None,
            origin: Some(origin("inv-2", 1)),
            delete_after_close_ms: None,
            created_at_ms: 43,
        })
        .await
        .expect("another child of the root");
    assert!(
        !store
            .discard_unopened_session(&SessionId::new("child-1"))
            .await
            .expect("discard a missing row")
    );
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Postgres + MinIO env"]
async fn pg_live_fork_point_is_judged_under_the_source_lock() {
    let store = live_store("session-graph-fork-lock", 1024).await;
    let universe_id = store.config().universe_id;
    let source = SessionId::new("fork-lock-source");
    store
        .create_session(CreateSession {
            metadata: Default::default(),
            session_id: source.clone(),
            display_name: None,
            display_name_source: None,
            origin: None,
            delete_after_close_ms: None,
            created_at_ms: 1,
        })
        .await
        .expect("create source");
    store
        .append(AppendSessionEvents {
            session_id: source.clone(),
            expected_head: None,
            events: vec![open_event(10)],
        })
        .await
        .expect("seed source");

    // Hold the source row the way an in-flight append does, so the fork finishes
    // its unlocked read and then waits on the lock.
    let mut append = store.pool().begin().await.expect("begin append");
    sqlx::query(
        "SELECT session_id FROM sessions WHERE universe_id = $1 AND session_id = $2 FOR UPDATE",
    )
    .bind(universe_id)
    .bind(source.as_str())
    .fetch_one(&mut *append)
    .await
    .expect("lock source");

    let fork_store = store.clone();
    let fork_source = source.clone();
    let fork = tokio::spawn(async move {
        fork_store
            .create_forked_session(CreateForkedSession {
                source_session_id: fork_source,
                session_id: SessionId::new("fork-lock-fork"),
                source_seq: EventSeq::new(2),
                created_at_ms: 20,
            })
            .await
    });
    loop {
        let waiting: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE pg_backend_pid() = ANY(pg_blocking_pids(pid)))",
        )
        .fetch_one(&mut *append)
        .await
        .expect("look for the waiting fork");
        if waiting {
            break;
        }
        assert!(
            !fork.is_finished(),
            "the fork must wait on the source lock before it judges the fork point"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    // The append lands a run that opens at the fork point and stays open.
    let opened = [
        (event_kind::RUN_ACCEPTED, 2_i64),
        (event_kind::RUN_STARTED, 3_i64),
    ];
    for (kind, seq) in opened {
        sqlx::query(
            "INSERT INTO session_events (universe_id, session_id, entry_json) VALUES ($1, $2, $3)",
        )
        .bind(universe_id)
        .bind(source.as_str())
        .bind(serde_json::json!({
            "position": { "seq": seq },
            "observed_at_ms": 11,
            "joins": { "run_id": "1" },
            "event": { "kind": kind, "version": 1, "payload": {} },
        }))
        .execute(&mut *append)
        .await
        .expect("insert run event");
    }
    sqlx::query("UPDATE sessions SET head_seq = 3 WHERE universe_id = $1 AND session_id = $2")
        .bind(universe_id)
        .bind(source.as_str())
        .execute(&mut *append)
        .await
        .expect("advance head");
    append.commit().await.expect("commit append");

    let error = fork
        .await
        .expect("fork task")
        .expect_err("a fork point inside the appended run is refused");
    assert!(matches!(
        error,
        SessionStoreError::InvalidForkPoint { source_seq, .. }
            if source_seq == EventSeq::new(2)
    ));
    assert_eq!(
        store.safe_fork_seq(&source).await.expect("safe fork seq"),
        EventSeq::new(1)
    );
    assert!(
        store
            .load_session(&SessionId::new("fork-lock-fork"))
            .await
            .expect("load refused fork")
            .is_none()
    );
    delete_fixture_universe(&store).await;
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Postgres + MinIO env"]
async fn pg_live_fork_stitches_reads_and_clamps_parent_tail() {
    let store = live_store("session-graph-fork", 1024).await;
    let root = SessionId::new("root-session");
    store
        .create_session(CreateSession {
            metadata: Default::default(),
            session_id: root.clone(),
            display_name: None,
            display_name_source: None,
            origin: None,
            delete_after_close_ms: None,
            created_at_ms: 1,
        })
        .await
        .expect("create root");
    store
        .append(AppendSessionEvents {
            session_id: root.clone(),
            expected_head: None,
            events: vec![open_event(10), open_event(11), open_event(12)],
        })
        .await
        .expect("append root");

    let fork = SessionId::new("fork-session");
    let fork_record = store
        .create_forked_session(CreateForkedSession {
            source_session_id: root.clone(),
            session_id: fork.clone(),
            source_seq: EventSeq::new(2),
            created_at_ms: 20,
        })
        .await
        .expect("fork root");
    assert_eq!(fork_record.source_session_id, Some(root.clone()));
    assert_eq!(fork_record.source_seq, Some(EventSeq::new(2)));
    assert_eq!(
        fork_record.head.as_ref().map(|head| head.seq),
        Some(EventSeq::new(2))
    );
    let appended = store
        .append(AppendSessionEvents {
            session_id: fork.clone(),
            expected_head: Some(SessionPosition {
                seq: EventSeq::new(2),
            }),
            events: vec![open_event(21), open_event(22)],
        })
        .await
        .expect("append fork");
    assert_eq!(
        appended
            .entries
            .iter()
            .map(|entry| entry.position.seq)
            .collect::<Vec<_>>(),
        vec![EventSeq::new(3), EventSeq::new(4)]
    );

    store
        .append(AppendSessionEvents {
            session_id: root,
            expected_head: Some(SessionPosition {
                seq: EventSeq::new(3),
            }),
            events: vec![open_event(30)],
        })
        .await
        .expect("append hidden parent tail");

    let child = SessionId::new("fork-child-session");
    store
        .create_forked_session(CreateForkedSession {
            source_session_id: fork.clone(),
            session_id: child.clone(),
            source_seq: EventSeq::new(3),
            created_at_ms: 40,
        })
        .await
        .expect("fork fork");
    store
        .append(AppendSessionEvents {
            session_id: child.clone(),
            expected_head: Some(SessionPosition {
                seq: EventSeq::new(3),
            }),
            events: vec![open_event(41)],
        })
        .await
        .expect("append child");

    let page = store
        .read_after(ReadSessionEvents {
            session_id: child,
            after: Some(EventSeq::new(1)),
            limit: 10,
        })
        .await
        .expect("read stitched child");
    assert_eq!(
        page.entries
            .iter()
            .map(|entry| entry.position.seq.as_u64())
            .collect::<Vec<_>>(),
        vec![2, 3, 4]
    );
    assert_eq!(
        page.entries
            .iter()
            .map(|entry| entry.observed_at_ms)
            .collect::<Vec<_>>(),
        vec![11, 21, 41]
    );
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Postgres + MinIO env"]
async fn pg_live_run_record_entries_are_read_by_run_id_across_a_fork() {
    let run = |at_ms, run_id: u64, event| {
        CoreAgentCodec
            .encode_uncommitted(&UncommittedCoreAgentEvent {
                observed_at_ms: at_ms,
                joins: CoreAgentJoins {
                    run_id: Some(RunId::new(run_id)),
                    ..CoreAgentJoins::default()
                },
                event,
            })
            .expect("encode event")
    };
    let started = |run_id| {
        CoreAgentEvent::Run(RunEvent::Started {
            run_id: RunId::new(run_id),
        })
    };
    let cancelled = |run_id| {
        CoreAgentEvent::Run(RunEvent::Cancelled {
            run_id: RunId::new(run_id),
        })
    };
    let store = live_store("session-run-records", 1024).await;
    let root = SessionId::new("root-session");
    store
        .create_session(CreateSession {
            metadata: Default::default(),
            session_id: root.clone(),
            display_name: None,
            display_name_source: None,
            origin: None,
            delete_after_close_ms: None,
            created_at_ms: 1,
        })
        .await
        .expect("create root");
    store
        .append(AppendSessionEvents {
            session_id: root.clone(),
            expected_head: None,
            events: vec![
                run(1, 1, started(1)),
                run(2, 1, cancelled(1)),
                // Same run, not one of the kinds a record is built from.
                run(
                    3,
                    2,
                    CoreAgentEvent::Run(RunEvent::CancellationRequested {
                        run_id: RunId::new(2),
                        requested_by: None,
                    }),
                ),
                run(4, 2, started(2)),
                open_event(5),
                run(6, 2, cancelled(2)),
                // Past the fork point, so the child never sees this.
                run(7, 3, started(3)),
            ],
        })
        .await
        .expect("append root");
    let fork = SessionId::new("fork-session");
    store
        .create_forked_session(CreateForkedSession {
            source_session_id: root,
            session_id: fork.clone(),
            source_seq: EventSeq::new(6),
            created_at_ms: 8,
        })
        .await
        .expect("fork");
    store
        .append(AppendSessionEvents {
            session_id: fork.clone(),
            expected_head: Some(SessionPosition {
                seq: EventSeq::new(6),
            }),
            events: vec![run(9, 3, started(3)), run(10, 3, cancelled(3))],
        })
        .await
        .expect("append fork");

    let read = |before, limit| {
        let store = &store;
        let session_id = fork.clone();
        async move {
            store
                .read_run_record_entries(ReadRunRecordEntries {
                    session_id,
                    before: RunId::new(before),
                    limit,
                })
                .await
                .expect("read run records")
                .iter()
                .map(|entry| entry.observed_at_ms)
                .collect::<Vec<_>>()
        }
    };
    assert_eq!(read(4, 2).await, vec![4, 6, 9, 10]);
    assert_eq!(read(2, 1).await, vec![1, 2]);
    assert_eq!(read(4, 100).await, vec![1, 2, 4, 6, 9, 10]);
    assert_eq!(read(1, 5).await, Vec::<u64>::new());
    delete_fixture_universe(&store).await;
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Postgres + MinIO env"]
async fn pg_live_deployment_universe_lifecycle_stats_and_purge() {
    // inline_threshold 8: the second blob lands in the object store, so the
    // purge has real external bytes to sweep.
    let store = live_store("operator-universe", 8).await;
    let pool = store.pool().clone();
    let universe_id = store.config().universe_id;

    // create_universe is idempotent; the live_store already ensured the row.
    assert!(
        !store_pg::create_universe(&pool, universe_id)
            .await
            .expect("create existing universe"),
        "existing universe must not report created"
    );
    let fresh_id = Uuid::new_v4();
    assert!(
        store_pg::create_universe(&pool, fresh_id)
            .await
            .expect("create fresh universe")
    );
    let fresh = store_pg::read_universe_stats(&pool, fresh_id)
        .await
        .expect("read fresh stats")
        .expect("fresh universe exists");
    assert!(fresh.created_at_ms > 0, "creation must be timestamped");
    assert_eq!(
        (fresh.sessions, fresh.workspaces, fresh.profiles),
        (0, 0, 0)
    );
    assert_eq!(fresh.last_activity_at_ms, None);

    // Populate the universe: a session with events, blobs (inline + object).
    let session_id = SessionId::new("operator-session");
    store
        .create_session(CreateSession {
            metadata: Default::default(),
            session_id: session_id.clone(),
            display_name: None,
            display_name_source: None,
            origin: None,
            delete_after_close_ms: None,
            created_at_ms: 5,
        })
        .await
        .expect("create session");
    store
        .append(AppendSessionEvents {
            session_id: session_id.clone(),
            expected_head: None,
            events: vec![open_event(42)],
        })
        .await
        .expect("append event");
    store
        .put_bytes(b"tiny".to_vec())
        .await
        .expect("put inline blob");
    store
        .put_bytes(b"external object payload".to_vec())
        .await
        .expect("put object blob");

    let stats = store_pg::read_universe_stats(&pool, universe_id)
        .await
        .expect("read stats")
        .expect("universe exists");
    assert_eq!(stats.sessions, 1);
    assert_eq!(stats.last_activity_at_ms, Some(42));
    assert!(stats.blob_bytes >= 27, "both blobs count into blob_bytes");
    let listed = store_pg::list_universe_stats(&pool)
        .await
        .expect("list stats");
    assert!(listed.iter().any(|entry| entry.universe_id == universe_id));

    let object_keys = store_pg::list_universe_object_keys(&pool, universe_id)
        .await
        .expect("list object keys");
    assert_eq!(object_keys.len(), 1, "only the large blob is external");
    let session_ids = store_pg::list_universe_session_ids(&pool, universe_id)
        .await
        .expect("list session ids");
    assert_eq!(session_ids, vec!["operator-session".to_owned()]);

    // Purge: sweep the external object, then delete the row (cascade).
    let object_store = store.object_store().expect("live object store").clone();
    for key in &object_keys {
        use object_store::ObjectStoreExt as _;
        object_store
            .delete(&object_store::path::Path::from(key.as_str()))
            .await
            .expect("delete external object");
    }
    assert!(
        store_pg::delete_universe(&pool, universe_id)
            .await
            .expect("delete universe")
    );
    assert!(
        !store_pg::delete_universe(&pool, universe_id)
            .await
            .expect("re-delete universe"),
        "delete is idempotent"
    );
    assert!(
        store_pg::read_universe_stats(&pool, universe_id)
            .await
            .expect("read purged stats")
            .is_none()
    );
    assert!(
        store
            .load_session(&session_id)
            .await
            .expect("load purged session")
            .is_none(),
        "sessions cascade with the universe row"
    );

    store_pg::delete_universe(&pool, fresh_id)
        .await
        .expect("clean up fresh universe");
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Postgres + MinIO env"]
async fn pg_live_blobs_use_inline_and_object_storage() {
    let store = live_store("blobs", 8).await;

    let inline_ref = store
        .put_bytes(b"small".to_vec())
        .await
        .expect("put inline blob");
    let object_ref = store
        .put_bytes(b"large object payload".to_vec())
        .await
        .expect("put object blob");

    assert_eq!(
        store
            .read_text(&inline_ref)
            .await
            .expect("read inline blob"),
        "small"
    );
    assert_eq!(
        store
            .read_text(&object_ref)
            .await
            .expect("read object blob"),
        "large object payload"
    );
    assert_eq!(
        store
            .stat_blob(&object_ref)
            .await
            .expect("stat object blob")
            .byte_len,
        20
    );

    let inline_layout = blob_layout(&store, &inline_ref).await;
    assert_eq!(inline_layout.storage_kind, "inline");
    assert!(inline_layout.has_inline_bytes);
    assert!(inline_layout.object_key.is_none());

    let object_layout = blob_layout(&store, &object_ref).await;
    assert_eq!(object_layout.storage_kind, "object");
    assert!(!object_layout.has_inline_bytes);
    assert!(
        object_layout
            .object_key
            .as_deref()
            .expect("object key")
            .contains(&format!(
                "universes/{}/cas/blobs",
                store.config().universe_id
            ))
    );
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Postgres + MinIO env"]
async fn pg_live_streamed_blobs_verify_ranges_reuse_and_reject_corruption() {
    use harness::storage::{BlobSource, BlobStoreError};

    struct Source {
        bytes: Vec<u8>,
        offset: usize,
        reads: usize,
    }
    #[async_trait::async_trait]
    impl BlobSource for Source {
        async fn read_chunk(&mut self, max_bytes: usize) -> Result<Vec<u8>, BlobStoreError> {
            assert!(max_bytes <= 256 * 1024, "stream reads must stay bounded");
            self.reads += 1;
            let end = (self.offset + max_bytes).min(self.bytes.len());
            let chunk = self.bytes[self.offset..end].to_vec();
            self.offset = end;
            Ok(chunk)
        }
    }

    let store = live_store("streamed-blobs", 64).await;
    // Exercise PostgreSQL inline slicing and a real multipart MinIO upload.
    for size in [31, 10 * 1024 * 1024 + 13] {
        let bytes: Vec<u8> = (0..size).map(|i| (i % 251) as u8).collect();
        let expected = BlobRef::from_bytes(&bytes);
        let mut source = Source {
            bytes: bytes.clone(),
            offset: 0,
            reads: 0,
        };
        assert_eq!(
            store
                .put_stream(&expected, size as u64, &mut source)
                .await
                .unwrap(),
            expected
        );
        assert_eq!(source.offset, size);
        let layout = blob_layout(&store, &expected).await;
        assert_eq!(
            layout.storage_kind,
            if size <= 64 { "inline" } else { "object" }
        );
        for offset in [0, 17, size.saturating_sub(7), size, size + 1] {
            let range = store
                .read_blob_range(&expected, offset as u64, 256 * 1024)
                .await
                .unwrap();
            assert_eq!(
                range,
                bytes[offset.min(size)..(offset + 256 * 1024).min(size)]
            );
        }
        let mut reader = store.open_blob(&expected).await.unwrap();
        let mut offset = 0;
        loop {
            let chunk = reader.read_chunk(33 * 1024).await.unwrap();
            if chunk.is_empty() {
                break;
            }
            assert!(chunk.len() <= 33 * 1024);
            assert_eq!(chunk, bytes[offset..offset + chunk.len()]);
            offset += chunk.len();
        }
        assert_eq!(offset, size);
        assert_eq!(store.read_bytes(&expected).await.unwrap(), bytes);

        age_all_blobs(&store, 1_000).await;
        let mut unused = Source {
            bytes: Vec::new(),
            offset: 0,
            reads: 0,
        };
        assert_eq!(
            store
                .put_stream(&expected, size as u64, &mut unused)
                .await
                .unwrap(),
            expected
        );
        assert_eq!(
            unused.reads, 0,
            "existing content must not be uploaded again"
        );
        assert_eq!(
            blob_layout(&store, &expected).await.object_key,
            layout.object_key
        );
        assert!(store.blob_timestamps(&expected).await.unwrap().unwrap().1 > 1_000);
        assert_eq!(store.put_bytes(bytes.clone()).await.unwrap(), expected);

        // Use an absent digest so both inline and multipart paths must verify
        // the input, rather than returning an already stored blob.
        let bad_ref = BlobRef::from_bytes(format!("wrong digest for {size}").as_bytes());
        let mut corrupted = Source {
            bytes,
            offset: 0,
            reads: 0,
        };
        assert!(matches!(
            store
                .put_stream(&bad_ref, size as u64, &mut corrupted)
                .await,
            Err(BlobStoreError::Store { .. })
        ));
        assert!(!store.has_blob(&bad_ref).await.unwrap());
        assert!(matches!(store.read_blob_range(&bad_ref, 0, 16).await,
            Err(BlobStoreError::NotFound { blob_ref }) if blob_ref == bad_ref));
    }
}

/// A machine far away can take minutes for a large file. Nobody waits for a
/// connection to the database meanwhile, and the file goes on after an interruption.
#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Postgres + MinIO env"]
async fn pg_live_a_slow_source_holds_no_connection_and_goes_on_later() {
    use harness::storage::{BlobSource, BlobStoreError};

    struct Machine {
        pool: PgPool,
        bytes: Vec<u8>,
        offset: usize,
        lost_at: usize,
        read: usize,
    }
    #[async_trait::async_trait]
    impl BlobSource for Machine {
        async fn skip(&mut self, bytes: u64) -> Result<bool, BlobStoreError> {
            self.offset = bytes as usize;
            Ok(true)
        }

        async fn read_chunk(&mut self, max_bytes: usize) -> Result<Vec<u8>, BlobStoreError> {
            // All that the pool has.
            let all = async { (self.pool.acquire().await, self.pool.acquire().await) };
            let all = tokio::time::timeout(std::time::Duration::from_secs(5), all).await;
            assert!(all.is_ok(), "the upload holds a connection");
            drop(all);
            if self.offset >= self.lost_at {
                return Err(BlobStoreError::Store {
                    message: "the machine is lost".into(),
                });
            }
            let end = (self.offset + max_bytes).min(self.bytes.len());
            let chunk = self.bytes[self.offset..end].to_vec();
            self.offset = end;
            self.read += chunk.len();
            Ok(chunk)
        }
    }

    let store = live_store("slow-source", 64).await;
    assert_eq!(store.pool().options().get_max_connections(), 2);
    let bytes: Vec<u8> = (0..20_000_000).map(|i| (i % 253) as u8).collect();
    let expected = BlobRef::from_bytes(&bytes);
    let machine = |lost_at| Machine {
        pool: store.pool().clone(),
        bytes: bytes.clone(),
        offset: 0,
        lost_at,
        read: 0,
    };
    let size = bytes.len() as u64;
    store
        .put_stream(&expected, size, &mut machine(12_000_000))
        .await
        .unwrap_err();
    assert!(!store.has_blob(&expected).await.unwrap());
    let mut back = machine(usize::MAX);
    store.put_stream(&expected, size, &mut back).await.unwrap();
    assert!(back.read < 9_000_000, "{} bytes were read again", back.read);
    assert_eq!(store.read_bytes(&expected).await.unwrap(), bytes);

    // Reading can begin anywhere as well.
    for offset in [0, 1, 19_999_990, 20_000_000, 20_000_001] {
        let mut reader = store.open_blob_at(&expected, offset).await.unwrap();
        let mut rest = Vec::new();
        loop {
            let chunk = reader.read_chunk(1 << 20).await.unwrap();
            if chunk.is_empty() {
                break;
            }
            rest.extend(chunk);
        }
        assert_eq!(rest, bytes[(offset as usize).min(bytes.len())..]);
    }
    delete_fixture_universe(&store).await;
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Postgres + MinIO env"]
async fn pg_live_event_appends_record_roots_and_reject_missing_blobs() {
    let store = live_store("graph", 1024).await;
    let session_id = SessionId::new("session-graph");
    store
        .create_session(CreateSession {
            metadata: Default::default(),
            session_id: session_id.clone(),
            display_name: None,
            display_name_source: None,
            origin: None,
            delete_after_close_ms: None,
            created_at_ms: 1,
        })
        .await
        .expect("create session");
    let first = store
        .put_bytes(b"first referenced payload".to_vec())
        .await
        .expect("put first");
    let second = store
        .put_bytes(b"second referenced payload".to_vec())
        .await
        .expect("put second");

    // seq 1 names `first`; seq 2 names both, nested and inside an array;
    // seq 3 names `second` again and mentions `first` only inside prose.
    store
        .append(AppendSessionEvents {
            session_id: session_id.clone(),
            expected_head: None,
            events: vec![
                ref_event(10, &[&first]),
                ref_event(11, &[&first, &second]),
                entries_event(
                    12,
                    vec![input_entry(
                        &second,
                        Some(format!("mentions {first} in prose")),
                    )],
                ),
            ],
        })
        .await
        .expect("append events");

    assert_eq!(
        events_embedding(&store, &session_id, &first).await,
        vec![1, 2],
        "first is embedded by seq 1 and 2, not by the prose mention in seq 3"
    );
    assert_eq!(
        events_embedding(&store, &session_id, &second).await,
        vec![2, 3],
        "second is embedded by seq 2 and 3"
    );

    // A later append retains the same session root without duplication.
    store
        .append(AppendSessionEvents {
            session_id: session_id.clone(),
            expected_head: Some(SessionPosition {
                seq: EventSeq::new(3),
            }),
            events: vec![ref_event(13, &[&first])],
        })
        .await
        .expect("append widening event");
    assert_eq!(
        events_embedding(&store, &session_id, &first).await,
        vec![1, 2, 4]
    );

    assert_eq!(
        session_root_count(&store, &session_id).await,
        2,
        "one root per session and digest"
    );

    // A ref the catalog does not hold fails the whole append and writes
    // nothing: the head stays where it was.
    let missing = BlobRef::from_bytes(b"never stored");
    let error = store
        .append(AppendSessionEvents {
            session_id: session_id.clone(),
            expected_head: Some(SessionPosition {
                seq: EventSeq::new(4),
            }),
            events: vec![ref_event(14, &[&second]), ref_event(15, &[&missing])],
        })
        .await
        .expect_err("dangling ref must fail the append");
    match error {
        SessionStoreError::MissingBlobs {
            session_id: failed,
            blob_refs,
        } => {
            assert_eq!(failed, session_id);
            assert_eq!(blob_refs, vec![missing]);
        }
        other => panic!("expected MissingBlobs, got {other:?}"),
    }
    assert_eq!(
        store
            .head(&session_id)
            .await
            .expect("head")
            .map(|head| head.seq.as_u64()),
        Some(4),
        "a rejected append leaves no events behind"
    );
    assert_eq!(
        events_embedding(&store, &session_id, &second).await,
        vec![2, 3]
    );

    // A digest that is someone's text is not a ref: it commits and retains nothing.
    let spoken = BlobRef::from_bytes(b"a digest a model replied with, never stored");
    store
        .append(AppendSessionEvents {
            session_id: session_id.clone(),
            expected_head: Some(SessionPosition {
                seq: EventSeq::new(4),
            }),
            events: vec![entries_event(
                14,
                vec![input_entry(&second, Some(spoken.to_string()))],
            )],
        })
        .await
        .expect("a digest in a preview commits");
    assert_eq!(
        store
            .head(&session_id)
            .await
            .expect("head")
            .map(|head| head.seq.as_u64()),
        Some(5)
    );

    // Edges are still the writer's job.
    let parent = store
        .put_bytes(b"parent manifest".to_vec())
        .await
        .expect("put parent");
    let child = store
        .put_bytes(b"child payload".to_vec())
        .await
        .expect("put child");
    store
        .record_blob_edges(vec![BlobEdge::contains(parent.clone(), child.clone())])
        .await
        .expect("record edge");
    let edge_count: i64 = sqlx::query_scalar(
        r#"
        SELECT count(*)
        FROM cas_blob_edges
        WHERE universe_id = $1
          AND parent_digest = $2
          AND child_digest = $3
          AND edge_kind = 'contains'
        "#,
    )
    .bind(store.config().universe_id)
    .bind(digest(&parent))
    .bind(digest(&child))
    .fetch_one(store.pool())
    .await
    .expect("count edge rows");
    assert_eq!(edge_count, 1);
    delete_fixture_universe(&store).await;
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires PostgreSQL and object storage"]
async fn pg_live_records_many_blob_edges_in_one_statement_and_ignores_repeats() {
    let store = live_store("blob-edge-batches", 1024).await;
    let parent = store
        .put_bytes(b"large folder manifest".to_vec())
        .await
        .expect("put parent");
    let mut children = Vec::new();
    for index in 0..6_001 {
        children.push(
            store
                .put_bytes(format!("file {index}").into_bytes())
                .await
                .expect("put child"),
        );
    }
    // More edges than one statement inserts, with one repeated edge.
    let mut edges: Vec<_> = children
        .iter()
        .map(|child| BlobEdge::contains(parent.clone(), child.clone()))
        .collect();
    edges.push(BlobEdge::contains(parent.clone(), children[42].clone()));
    store
        .record_blob_edges(edges.clone())
        .await
        .expect("record edges");
    store
        .record_blob_edges(edges)
        .await
        .expect("record the same edges again");
    let edge_count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM cas_blob_edges WHERE universe_id = $1 AND parent_digest = $2",
    )
    .bind(store.config().universe_id)
    .bind(digest(&parent))
    .fetch_one(store.pool())
    .await
    .expect("count edge rows");
    assert_eq!(edge_count, 6_001);
    delete_fixture_universe(&store).await;
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires PostgreSQL and object storage"]
async fn pg_live_a_value_postgres_cannot_hold_is_a_data_rejection_and_writes_nothing() {
    let store = live_store("data-rejection", 1024).await;
    let session_id = SessionId::new("session-nul");
    store
        .create_session(CreateSession {
            metadata: Default::default(),
            session_id: session_id.clone(),
            display_name: None,
            display_name_source: None,
            origin: None,
            delete_after_close_ms: None,
            created_at_ms: 1,
        })
        .await
        .expect("create");

    // jsonb refuses it, with 22P05.
    let error = store
        .append(AppendSessionEvents {
            session_id: session_id.clone(),
            expected_head: None,
            events: vec![{
                // The codec replaces NUL, so only a writer bypassing it can send one.
                let mut event = ref_event(2, &[]);
                let nul = serde_json::Value::String("a\0b".to_owned());
                event.event.payload["run"]["steering_accepted"]["run_label"] = nul;
                event
            }],
        })
        .await
        .expect_err("jsonb cannot hold NUL");
    assert!(
        matches!(error, SessionStoreError::DataRejected { .. }),
        "{error:?}"
    );
    assert!(error.is_data_rejection());
    assert_eq!(store.head(&session_id).await.expect("head"), None);

    // text refuses it, with 22021, here and when a session is created.
    let error = store
        .set_session_display_name(&session_id, Some("a\0b".to_owned()), None)
        .await
        .expect_err("text cannot hold NUL");
    assert!(
        matches!(error, SessionStoreError::DataRejected { .. }),
        "{error:?}"
    );
    let error = store
        .create_session(CreateSession {
            metadata: Default::default(),
            session_id: SessionId::new("session-nul-name"),
            display_name: Some("a\0b".to_owned()),
            display_name_source: None,
            origin: None,
            delete_after_close_ms: None,
            created_at_ms: 1,
        })
        .await
        .expect_err("text cannot hold NUL");
    assert!(
        matches!(error, SessionStoreError::DataRejected { .. }),
        "{error:?}"
    );

    // What the session codec encodes always fits, NUL or not.
    let mut drive =
        harness::CoreAgentDrive::from_replayed(session_id.clone(), harness::CoreAgentState::new());
    let content_ref = put_blob(&store, "catalog body").await;
    let commands = [
        harness::CoreAgentCommand::OpenSession {
            config: harness::SessionConfig::new(harness::ModelSelection {
                api_kind: harness::ProviderApiKind::OpenAiCompletions,
                provider_id: "openai".to_owned(),
                model: "gpt-test".to_owned(),
            }),
            origin: Default::default(),
        },
        harness::CoreAgentCommand::UpsertContext {
            expected_revision: None,
            key: harness::ContextEntryKey::new("client.catalog"),
            entry: harness::ContextEntryInput {
                kind: harness::ContextEntryKind::Catalog {
                    title: "cat\0alog".to_owned(),
                },
                content: harness::ContentRef::text(content_ref),
                preview: Some("cat\0alog".to_owned()),
                origin: None,
                provenance_ref: None,
                token_estimate: None,
            },
        },
    ];
    for command in commands {
        let harness::CoreAgentAction::AppendEvents {
            expected_head,
            events,
        } = drive.admit_command(command, 3).expect("admit")
        else {
            panic!("expected an append");
        };
        let appended = store
            .append(AppendSessionEvents {
                session_id: session_id.clone(),
                expected_head,
                events,
            })
            .await
            .expect("an encoded event commits");
        drive.resume_appended(appended.entries).expect("resume");
    }
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Postgres + MinIO env"]
async fn pg_live_put_of_existing_content_touches_without_rewriting() {
    let store = live_store("touch", 8).await;
    let inline_ref = store
        .put_bytes(b"tiny".to_vec())
        .await
        .expect("put inline blob");
    let object_ref = store
        .put_bytes(b"large object payload".to_vec())
        .await
        .expect("put object blob");
    for blob_ref in [&inline_ref, &object_ref] {
        let (created_at_ms, touched_at_ms) = store
            .blob_timestamps(blob_ref)
            .await
            .expect("timestamps")
            .expect("blob exists");
        assert!(created_at_ms > 0);
        assert_eq!(created_at_ms, touched_at_ms, "a first put stamps both");
    }
    let object_etag_before = blob_object_etag(&store, &object_ref).await;

    // Age both rows, then put the same content again: only the touch
    // moves, creation time stays, and the object row keeps its upload.
    age_all_blobs(&store, 1_000).await;
    assert_eq!(
        store
            .put_bytes(b"tiny".to_vec())
            .await
            .expect("re-put inline"),
        inline_ref
    );
    assert_eq!(
        store
            .put_bytes(b"large object payload".to_vec())
            .await
            .expect("re-put object"),
        object_ref
    );
    for blob_ref in [&inline_ref, &object_ref] {
        let (created_at_ms, touched_at_ms) = store
            .blob_timestamps(blob_ref)
            .await
            .expect("timestamps")
            .expect("blob exists");
        assert_eq!(created_at_ms, 1_000, "creation time is never rewritten");
        assert!(touched_at_ms > 1_000, "a repeated put touches the row");
    }
    assert_eq!(
        blob_object_etag(&store, &object_ref).await,
        object_etag_before,
        "existing objects are not re-uploaded"
    );
    assert_eq!(
        store.read_bytes(&object_ref).await.expect("read object"),
        b"large object payload".to_vec()
    );
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Postgres + MinIO env"]
async fn pg_live_sweep_frees_only_unreachable_blobs_after_grace() {
    let store = live_store("sweep", 8).await;
    let universe_id = store.config().universe_id;
    let pinned = harness_blob_refs();
    ensure_harness_blobs(&store).await.expect("engine blobs");

    // Holders of every kind. Payloads exceed the 8-byte inline threshold so
    // the object phase is exercised too.
    let put = |content: &'static str| put_blob(&store, content);
    let only_doomed = put("referenced only by the doomed session").await;
    let shared = put("referenced by the doomed and the surviving session").await;
    let checkpoint_state = put("checkpoint state of the surviving session").await;
    let snapshot_manifest = put("vfs snapshot manifest").await;
    let workspace_head = put("vfs workspace head manifest").await;
    let workspace_base = put("vfs workspace base manifest").await;
    let workspace_revision = put("vfs workspace earlier revision").await;
    let bot_document = put("bot event document").await;
    let bot_prompt = put("bot event prompt rendering").await;
    let parent = put("nested parent that embeds a child ref").await;
    let child = put("nested child referenced by an edge only").await;
    let unreferenced_object = put("unreferenced object-backed payload").await;
    let unreferenced_inline = put("tiny").await;

    let doomed = SessionId::new("doomed");
    let survivor = SessionId::new("survivor");
    for (session_id, refs) in [
        (&doomed, vec![&only_doomed, &shared]),
        (&survivor, vec![&shared]),
    ] {
        store
            .create_session(CreateSession {
                metadata: Default::default(),
                session_id: session_id.clone(),
                display_name: None,
                display_name_source: None,
                origin: None,
                delete_after_close_ms: None,
                created_at_ms: 1,
            })
            .await
            .expect("create session");
        let mut events = refs
            .into_iter()
            .enumerate()
            .map(|(index, blob_ref)| ref_event(10 + index as u64, &[blob_ref]))
            .collect::<Vec<_>>();
        events.push(closed_event(20));
        store
            .append(AppendSessionEvents {
                session_id: session_id.clone(),
                expected_head: None,
                events,
            })
            .await
            .expect("append session events");
    }
    assert!(
        store
            .advance_checkpoint(AdvanceSessionCheckpoint {
                checkpoint: SessionCheckpoint {
                    session_id: survivor.clone(),
                    through_seq: EventSeq::new(1),
                    format_version: 1,
                    state_ref: checkpoint_state.clone(),
                    lineage_source_session_id: None,
                    lineage_source_seq: None,
                    byte_len: 1,
                    created_at_ms: 20,
                },
            })
            .await
            .expect("advance checkpoint")
    );
    sqlx::query(
        r#"
        INSERT INTO vfs_snapshots (universe_id, digest, source_json, created_at_ms)
        VALUES ($1, $2, '{"kind":"test"}', 1)
        "#,
    )
    .bind(universe_id)
    .bind(digest(&snapshot_manifest))
    .execute(store.pool())
    .await
    .expect("insert vfs snapshot");
    sqlx::query(
        r#"
        INSERT INTO vfs_workspaces (
            universe_id, workspace_id, base_snapshot_digest, head_snapshot_digest,
            head_files, head_bytes, revision, created_at_ms, updated_at_ms
        )
        VALUES ($1, 'ws-sweep', $2, $3, 0, 0, 0, 1, 1)
        "#,
    )
    .bind(universe_id)
    .bind(digest(&workspace_base))
    .bind(digest(&workspace_head))
    .execute(store.pool())
    .await
    .expect("insert vfs workspace");
    sqlx::query(
        r#"
        INSERT INTO vfs_workspace_revisions (
            universe_id, workspace_id, revision, snapshot_digest, files, bytes,
            created_at_ms, kind, author_json
        )
        VALUES ($1, 'ws-sweep', 0, $2, 0, 0, 1, 'change', '{"kind":"system"}')
        "#,
    )
    .bind(universe_id)
    .bind(digest(&workspace_revision))
    .execute(store.pool())
    .await
    .expect("insert vfs workspace revision");
    sqlx::query(
        r#"
        INSERT INTO bots (universe_id, bot_id, revision, document_json, created_at_ms, updated_at_ms)
        VALUES ($1, 'sweep-bot', 1, '{}', 1, 1)
        "#,
    )
    .bind(universe_id)
    .execute(store.pool())
    .await
    .expect("insert bot");
    sqlx::query(
        r#"
        INSERT INTO bot_events (
            universe_id, bot_id, event_id, seq, kind, summary, occurred_at_ms, received_at_ms,
            document_ref, prompt_ref
        )
        VALUES ($1, 'sweep-bot', 'evt-1', 1, 'test.event', 'holds blobs', 1, 1, $2, $3)
        "#,
    )
    .bind(universe_id)
    .bind(bot_document.as_str())
    .bind(bot_prompt.as_str())
    .execute(store.pool())
    .await
    .expect("insert bot event");
    // This fixture writes the event directly; production insertion records these
    // roots in the same transaction (covered by the bot-store live tests).
    sqlx::query("INSERT INTO cas_bot_event_roots (universe_id, bot_id, event_id, digest) SELECT $1, 'sweep-bot', 'evt-1', unnest($2::text[])")
        .bind(universe_id)
        .bind([&bot_document, &bot_prompt].map(digest))
        .execute(store.pool()).await.expect("fixture bot roots");
    store
        .record_blob_edges(vec![BlobEdge::contains(parent.clone(), child.clone())])
        .await
        .expect("record edge");

    // Everything is old; the cutoff is far in the future of the aged rows
    // but before "now", so a fresh put stays inside the grace.
    age_all_blobs(&store, 1_000).await;
    let fresh = put("fresh unreferenced upload inside the grace").await;
    let cutoff_ms = 2_000;

    // With the doomed session still present nothing it references is
    // collectable; only the truly unreferenced blobs and the parent are.
    let before_delete = candidate_refs(&store, cutoff_ms, &pinned).await;
    assert_eq!(
        before_delete,
        sorted([&parent, &unreferenced_object, &unreferenced_inline])
    );

    store
        .delete_closed_sessions_with_options(
            DeleteClosedSessions {
                session_id: doomed.clone(),
                cascade: true,
                due_at_or_before_ms: None,
            },
            true,
            false,
        )
        .await
        .expect("delete doomed session");
    assert_eq!(
        candidate_refs(&store, cutoff_ms, &pinned).await,
        before_delete
    );
    store
        .purge_deleted_session(doomed.as_str())
        .await
        .expect("purge doomed session");
    let candidates = store
        .list_sweep_candidates(cutoff_ms, &pinned, 1024)
        .await
        .expect("list candidates");
    let candidate_set = sorted(candidates.iter().map(|candidate| &candidate.blob_ref));
    assert_eq!(
        candidate_set,
        sorted([
            &only_doomed,
            &parent,
            &unreferenced_object,
            &unreferenced_inline
        ]),
        "shared, held, pinned, fresh, and edge-protected blobs are not candidates"
    );
    let object_keys = candidates
        .iter()
        .filter_map(|candidate| candidate.object_key.clone())
        .collect::<Vec<_>>();
    assert_eq!(
        object_keys.len(),
        3,
        "three candidates exceed the inline threshold"
    );
    let inline_candidate = candidates
        .iter()
        .find(|candidate| candidate.blob_ref == unreferenced_inline)
        .expect("inline candidate");
    assert!(inline_candidate.object_key.is_none());
    assert_eq!(inline_candidate.byte_len, 4);

    let deleted = store
        .delete_dead_blobs(&candidate_set, cutoff_ms, &pinned)
        .await
        .expect("delete dead blobs");
    assert_eq!(
        sorted(deleted.iter().map(|candidate| &candidate.blob_ref)),
        candidate_set,
        "the guarded delete removes exactly the listed candidates"
    );
    let outcome = store.delete_blob_objects(&object_keys).await;
    assert_eq!(outcome.deleted, 3);
    assert!(outcome.failures.is_empty(), "{:?}", outcome.failures);
    for key in &object_keys {
        use object_store::ObjectStoreExt as _;
        let head = store
            .object_store()
            .expect("live object store")
            .head(&object_store::path::Path::from(key.as_str()))
            .await;
        assert!(
            matches!(head, Err(object_store::Error::NotFound { .. })),
            "object {key} must be gone, got {head:?}"
        );
    }
    for gone in [
        &only_doomed,
        &parent,
        &unreferenced_object,
        &unreferenced_inline,
    ] {
        assert!(
            !store.has_blob(gone).await.expect("has"),
            "{gone} must be collected"
        );
    }
    for kept in [
        &shared,
        &checkpoint_state,
        &snapshot_manifest,
        &workspace_head,
        &workspace_base,
        &workspace_revision,
        &bot_document,
        &bot_prompt,
        &child,
        &fresh,
    ]
    .into_iter()
    .chain(pinned.iter())
    {
        assert!(
            store.has_blob(kept).await.expect("has"),
            "{kept} must survive"
        );
    }

    // The deleted parent's edge cascaded, so the child drains next; then
    // the sweep is a no-op.
    assert_eq!(
        candidate_refs(&store, cutoff_ms, &pinned).await,
        vec![child.clone()]
    );
    let deleted = store
        .delete_dead_blobs(std::slice::from_ref(&child), cutoff_ms, &pinned)
        .await
        .expect("delete child");
    assert_eq!(deleted.len(), 1);
    assert!(candidate_refs(&store, cutoff_ms, &pinned).await.is_empty());
    assert!(
        store
            .delete_dead_blobs(&[shared.clone(), fresh.clone()], cutoff_ms, &pinned)
            .await
            .expect("guarded delete of live blobs")
            .is_empty(),
        "the delete statement re-checks liveness and age"
    );

    // Advancing the checkpoint releases the previous state blob.
    let next_state = put("next checkpoint state of the surviving session").await;
    assert!(
        store
            .advance_checkpoint(AdvanceSessionCheckpoint {
                checkpoint: SessionCheckpoint {
                    session_id: survivor.clone(),
                    through_seq: EventSeq::new(2),
                    format_version: 1,
                    state_ref: next_state.clone(),
                    lineage_source_session_id: None,
                    lineage_source_seq: None,
                    byte_len: 1,
                    created_at_ms: 30,
                },
            })
            .await
            .expect("advance checkpoint again")
    );
    assert_eq!(
        candidate_refs(&store, cutoff_ms, &pinned).await,
        vec![checkpoint_state.clone()],
        "the superseded state is collectable; the current one is fresh and held"
    );

    // Once the fresh upload ages past the grace it goes too.
    age_all_blobs(&store, 1_000).await;
    assert_eq!(
        candidate_refs(&store, cutoff_ms, &pinned).await,
        sorted([&checkpoint_state, &fresh])
    );
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Postgres + MinIO env"]
async fn pg_live_sweep_follows_fork_trees_and_clone_roots() {
    let store = live_store("sweep-lineage", 8).await;
    let pinned = harness_blob_refs();
    let config_blob = store
        .put_bytes(b"session config blob shared by lineage".to_vec())
        .await
        .expect("put config");
    let fork_only = store
        .put_bytes(b"blob only the fork references".to_vec())
        .await
        .expect("put fork blob");

    let root = SessionId::new("lineage-root");
    store
        .create_session(CreateSession {
            metadata: Default::default(),
            session_id: root.clone(),
            display_name: None,
            display_name_source: None,
            origin: None,
            delete_after_close_ms: None,
            created_at_ms: 1,
        })
        .await
        .expect("create root");
    store
        .append(AppendSessionEvents {
            session_id: root.clone(),
            expected_head: None,
            events: vec![ref_event(10, &[&config_blob]), closed_event(11)],
        })
        .await
        .expect("append root events");
    // A history fork reads the root's events by reference and roots only
    // what it appends itself.
    let fork = SessionId::new("lineage-fork");
    store
        .create_forked_session(CreateForkedSession {
            source_session_id: root.clone(),
            session_id: fork.clone(),
            source_seq: EventSeq::new(1),
            created_at_ms: 20,
        })
        .await
        .expect("fork root");
    store
        .append(AppendSessionEvents {
            session_id: fork.clone(),
            expected_head: Some(SessionPosition {
                seq: EventSeq::new(1),
            }),
            events: vec![ref_event(21, &[&fork_only]), closed_event(22)],
        })
        .await
        .expect("append fork events");
    assert!(
        events_embedding(&store, &fork, &config_blob)
            .await
            .is_empty(),
        "inherited events are the source's rows"
    );
    assert_eq!(events_embedding(&store, &fork, &fork_only).await, vec![2]);
    // A config-only clone re-appends the config and so re-roots it.
    let clone = SessionId::new("lineage-clone");
    store
        .create_cloned_session(CreateClonedSession {
            source_session_id: root.clone(),
            session_id: clone.clone(),
            created_at_ms: 30,
            opening_events: vec![ref_event(31, &[&config_blob]), closed_event(32)],
        })
        .await
        .expect("clone root");
    assert_eq!(
        events_embedding(&store, &clone, &config_blob).await,
        vec![1]
    );

    age_all_blobs(&store, 1_000).await;
    let cutoff_ms = 2_000;
    assert!(candidate_refs(&store, cutoff_ms, &pinned).await.is_empty());

    // Deleting the fork tree (root + fork) frees what only the fork used;
    // the clone keeps the config blob alive after its source is gone.
    let deleted = store
        .delete_closed_sessions(DeleteClosedSessions {
            session_id: root.clone(),
            cascade: true,
            due_at_or_before_ms: None,
        })
        .await
        .expect("delete fork tree");
    assert_eq!(deleted.deleted_session_ids.len(), 2);
    assert_eq!(
        candidate_refs(&store, cutoff_ms, &pinned).await,
        vec![fork_only.clone()]
    );
    store
        .delete_closed_sessions(DeleteClosedSessions {
            session_id: clone.clone(),
            cascade: false,
            due_at_or_before_ms: None,
        })
        .await
        .expect("delete clone");
    assert_eq!(
        candidate_refs(&store, cutoff_ms, &pinned).await,
        sorted([&config_blob, &fork_only])
    );
}

async fn put_blob(store: &PgStore, content: &str) -> BlobRef {
    store
        .put_bytes(content.as_bytes().to_vec())
        .await
        .expect("put blob")
}

/// Inspect event JSON independently of the store-maintained roots.
async fn events_embedding(store: &PgStore, session_id: &SessionId, blob_ref: &BlobRef) -> Vec<i64> {
    sqlx::query_scalar(
        r#"
        SELECT seq
        FROM session_events
        WHERE universe_id = $1
          AND session_id = $2
          AND jsonb_path_query_array(entry_json,
              '$.** ? (@.type() == "string" && @ like_regex "^sha256:[0-9a-f]{64}$")')
              @> jsonb_build_array($3::text)
        ORDER BY seq
        "#,
    )
    .bind(store.config().universe_id)
    .bind(session_id.as_str())
    .bind(blob_ref.as_str())
    .fetch_all(store.pool())
    .await
    .expect("load embedding events")
}

async fn candidate_refs(store: &PgStore, cutoff_ms: u64, pinned: &[BlobRef]) -> Vec<BlobRef> {
    sorted(
        store
            .list_sweep_candidates(cutoff_ms, pinned, 1024)
            .await
            .expect("list sweep candidates")
            .iter()
            .map(|candidate| &candidate.blob_ref),
    )
}

fn sorted<'a>(refs: impl IntoIterator<Item = &'a BlobRef>) -> Vec<BlobRef> {
    let mut refs = refs.into_iter().cloned().collect::<Vec<_>>();
    refs.sort();
    refs
}

async fn age_all_blobs(store: &PgStore, at_ms: i64) {
    sqlx::query(
        r#"
        UPDATE cas_blobs
        SET created_at_ms = LEAST(created_at_ms, $2), touched_at_ms = $2
        WHERE universe_id = $1
        "#,
    )
    .bind(store.config().universe_id)
    .bind(at_ms)
    .execute(store.pool())
    .await
    .expect("age blobs");
}

async fn blob_object_etag(store: &PgStore, blob_ref: &BlobRef) -> Option<String> {
    sqlx::query_scalar(
        r#"
        SELECT object_etag
        FROM cas_blobs
        WHERE universe_id = $1 AND digest = $2
        "#,
    )
    .bind(store.config().universe_id)
    .bind(digest(blob_ref))
    .fetch_one(store.pool())
    .await
    .expect("load object etag")
}

fn encoded_event(at_ms: u64, event: CoreAgentEvent) -> UncommittedStoredEvent {
    CoreAgentCodec
        .encode_uncommitted(&UncommittedCoreAgentEvent {
            observed_at_ms: at_ms,
            joins: CoreAgentJoins::default(),
            event,
        })
        .expect("encode event")
}

fn input_entry(content: &BlobRef, preview: Option<String>) -> ContextEntryInput {
    ContextEntryInput {
        kind: ContextEntryKind::Message {
            role: ContextMessageRole::User,
        },
        content: ContentRef::text(content.clone()),
        preview,
        origin: None,
        provenance_ref: None,
        token_estimate: None,
    }
}

fn entries_event(at_ms: u64, input: Vec<ContextEntryInput>) -> UncommittedStoredEvent {
    encoded_event(
        at_ms,
        CoreAgentEvent::Run(RunEvent::SteeringAccepted {
            submission_id: harness::SubmissionId::new(format!("steer-{at_ms}")),
            run_id: RunId::new(1),
            steering_id: SteeringId::new(1),
            input,
            requested_by: None,
        }),
    )
}

/// A real event holding each ref as typed content, which is what makes it a root.
fn ref_event(at_ms: u64, refs: &[&BlobRef]) -> UncommittedStoredEvent {
    entries_event(
        at_ms,
        refs.iter()
            .map(|blob_ref| input_entry(blob_ref, None))
            .collect(),
    )
}

fn closed_event(at_ms: u64) -> UncommittedStoredEvent {
    encoded_event(
        at_ms,
        CoreAgentEvent::Lifecycle(CoreAgentLifecycleEvent::Closed),
    )
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Postgres + MinIO env"]
async fn pg_live_vfs_catalog_tracks_workspace_heads() {
    let store = live_store("vfs-catalog", 1024).await;
    let snapshot_ref = store
        .put_bytes(b"snapshot manifest".to_vec())
        .await
        .expect("put snapshot manifest");
    let next_ref = store
        .put_bytes(b"next snapshot manifest".to_vec())
        .await
        .expect("put next snapshot manifest");

    let snapshot = VfsSnapshotRecord {
        snapshot_ref: snapshot_ref.clone(),
        source: VfsSnapshotSource::new("inline").with_subject("seed"),
        display_name: Some("Seed".to_string()),
        created_at_ms: 1,
    };
    store
        .record_snapshot(snapshot.clone())
        .await
        .expect("record snapshot");
    assert_eq!(
        store
            .read_snapshot(&snapshot_ref)
            .await
            .expect("read snapshot"),
        snapshot
    );

    let workspace_id = VfsWorkspaceId::new("workspace-1");
    let workspace = store
        .create_workspace(CreateVfsWorkspaceRecord {
            workspace_id: workspace_id.clone(),
            display_name: Some("Scratch".to_string()),
            base_snapshot_ref: Some(snapshot_ref.clone()),
            head_snapshot_ref: snapshot_ref.clone(),
            head_totals: VfsTotals { files: 1, bytes: 8 },
            author: RevisionAuthor::System,
            created_at_ms: 2,
        })
        .await
        .expect("create workspace");
    assert_eq!(workspace.revision, 0);
    assert_eq!(workspace.display_name.as_deref(), Some("Scratch"));
    assert_eq!(workspace.head_totals, VfsTotals { files: 1, bytes: 8 });
    assert!(matches!(
        store
            .create_workspace(CreateVfsWorkspaceRecord {
                workspace_id: workspace_id.clone(),
                display_name: None,
                base_snapshot_ref: None,
                head_snapshot_ref: snapshot_ref.clone(),
                head_totals: VfsTotals::default(),
                author: RevisionAuthor::System,
                created_at_ms: 3,
            })
            .await,
        Err(VfsCatalogError::AlreadyExists { .. })
    ));

    let updated = store
        .commit_workspace(CommitWorkspace {
            workspace_id: workspace_id.clone(),
            expected_revision: Some(0),
            display_name: Some("Scratch v2".to_string()),
            revisions: vec![NewRevision::change(
                EditedTree {
                    snapshot_ref: next_ref,
                    totals: VfsTotals {
                        files: 2,
                        bytes: 16,
                    },
                },
                RevisionAuthor::System,
            )],
            updated_at_ms: 4,
        })
        .await
        .expect("advance workspace head");
    assert_eq!(updated.revision, 1);
    assert_eq!(updated.display_name.as_deref(), Some("Scratch v2"));
    assert_eq!(
        updated.head_totals,
        VfsTotals {
            files: 2,
            bytes: 16
        }
    );
    assert!(matches!(
        store
            .commit_workspace(CommitWorkspace {
                workspace_id: workspace_id.clone(),
                expected_revision: Some(0),
                display_name: None,
                revisions: vec![NewRevision::change(
                    EditedTree {
                        snapshot_ref: snapshot_ref.clone(),
                        totals: VfsTotals::default(),
                    },
                    RevisionAuthor::System,
                )],
                updated_at_ms: 5,
            })
            .await,
        Err(VfsCatalogError::RevisionConflict {
            actual_revision: 1,
            ..
        })
    ));

    let listed = store.list_workspaces().await.expect("list workspaces");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].workspace_id, workspace_id);
    assert_eq!(listed[0].display_name.as_deref(), Some("Scratch v2"));
    assert_eq!(
        listed[0].head_totals,
        VfsTotals {
            files: 2,
            bytes: 16
        }
    );

    let deleted = store
        .delete_workspace(&workspace_id)
        .await
        .expect("delete workspace");
    assert_eq!(deleted.workspace_id, workspace_id);
    assert!(matches!(
        store.read_workspace(&deleted.workspace_id).await,
        Err(VfsCatalogError::NotFound { .. })
    ));
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Postgres + MinIO env"]
async fn pg_live_profile_put_creates_and_replaces() {
    use api::{AgentProfileInput, ProfileDocument, ProfileId};

    let store = live_store("profile-put", 1024).await;
    let profile_id = ProfileId::new("support");
    let input = |instructions: &str| AgentProfileInput {
        profile_id: profile_id.clone(),
        display_name: Some("Support".to_owned()),
        description: None,
        document: ProfileDocument {
            config: api::AgentConfig {
                instructions: Some(instructions.to_owned()),
                ..Default::default()
            },
            ..ProfileDocument::default()
        },
    };

    // Absent profile: put creates at revision 1 even with an expected revision.
    let created = store
        .put_agent_profile(input("v1"), Some(7), 10)
        .await
        .expect("put creates absent profile")
        .profile;
    assert_eq!(created.revision, 1);
    assert_eq!(created.created_at_ms, 10);

    // Existing profile: put replaces the whole document and bumps the revision.
    let replaced = store
        .put_agent_profile(
            AgentProfileInput {
                display_name: Some("Support v2".to_owned()),
                ..input("v2")
            },
            None,
            20,
        )
        .await
        .expect("put replaces existing profile")
        .profile;
    assert_eq!(replaced.revision, 2);
    assert_eq!(replaced.created_at_ms, 10);
    assert_eq!(replaced.updated_at_ms, 20);
    assert_eq!(replaced.display_name.as_deref(), Some("Support v2"));
    assert_eq!(replaced.document.config.instructions.as_deref(), Some("v2"));

    // Stale expected revision on an existing profile is a conflict.
    assert!(matches!(
        store.put_agent_profile(input("v3"), Some(1), 30).await,
        Err(ProfileError::RevisionConflict {
            expected: 1,
            actual: 2,
            ..
        })
    ));

    // Matching expected revision replaces.
    let third = store
        .put_agent_profile(input("v3"), Some(2), 30)
        .await
        .expect("put with matching expected revision");
    assert!(third.added);
    assert_eq!(third.profile.revision, 3);

    // Saving the same again adds nothing, and a stale editor is still told.
    let same = store
        .put_agent_profile(input("v3"), Some(3), 40)
        .await
        .expect("put without a change");
    assert!(!same.added);
    assert_eq!(same.profile, third.profile);
    assert!(matches!(
        store.put_agent_profile(input("v3"), Some(1), 40).await,
        Err(ProfileError::RevisionConflict { actual: 3, .. })
    ));
    assert_eq!(
        profile_revisions(&store, &profile_id, None, 10).await,
        [3, 2, 1]
    );
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Postgres + MinIO env"]
async fn pg_live_a_profile_that_cannot_be_read_is_replaced() {
    use api::{AgentProfileInput, ProfileDocument, ProfileId};

    let store = live_store("profile-unreadable", 1024).await;
    let profile_id = ProfileId::new("old");
    let input = || AgentProfileInput {
        profile_id: profile_id.clone(),
        display_name: None,
        description: None,
        document: ProfileDocument::default(),
    };
    store.create_agent_profile(input(), 10).await.unwrap();
    // One does not decode, and the other breaks a rule.
    for (revision, document) in [
        (1, serde_json::json!({ "config": { "features": {} } })),
        (
            2,
            serde_json::json!({ "tools": { "codeMode": { "maxToolCalls": 0 } } }),
        ),
    ] {
        sqlx::query(
            "UPDATE agent_profile_revisions SET document_json = $4
             WHERE universe_id = $1 AND profile_id = $2 AND revision = $3",
        )
        .bind(store.config().universe_id)
        .bind(profile_id.as_str())
        .bind(revision)
        .bind(document)
        .execute(store.pool())
        .await
        .unwrap();
        assert!(matches!(
            store.read_agent_profile(&profile_id).await,
            Err(ProfileError::Unreadable { revision: read, .. }) if read == revision as u64
        ));
        let expected = Some(revision as u64);
        let saved = store.put_agent_profile(input(), expected, 20).await;
        let saved = saved.expect("a save replaces it");
        assert!(saved.added);
        assert_eq!(saved.profile.revision, revision as u64 + 1);
        assert_eq!(
            store.read_agent_profile(&profile_id).await.unwrap(),
            saved.profile
        );
    }
}

async fn profile_revisions(
    store: &PgStore,
    profile_id: &api::ProfileId,
    before: Option<u64>,
    limit: u32,
) -> Vec<u64> {
    store
        .list_agent_profile_revisions(profile_id, before, limit)
        .await
        .expect("list profile revisions")
        .into_iter()
        .map(|revision| revision.revision)
        .collect()
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Postgres + MinIO env"]
async fn pg_live_profile_revisions_outlive_the_profile() {
    use api::{AgentProfileInput, ProfileDocument, ProfileId};

    let store = live_store("profile-revisions", 1024).await;
    let profile_id = ProfileId::new("coder");
    let input = |name: &str| AgentProfileInput {
        profile_id: profile_id.clone(),
        display_name: Some(name.to_owned()),
        description: None,
        document: ProfileDocument::default(),
    };
    let put = async |name: &str, now_ms| {
        store
            .put_agent_profile(input(name), None, now_ms)
            .await
            .expect("save the profile")
    };
    let first = put("One", 10).await.profile;
    let second = put("Two", 20).await.profile;

    let read = async |revision| {
        store
            .read_agent_profile_revision(&profile_id, revision)
            .await
    };
    assert_eq!(read(1).await.expect("read the first revision"), first);
    assert_eq!(read(2).await.expect("read the second revision"), second);
    assert!(matches!(
        read(3).await,
        Err(ProfileError::RevisionNotFound { revision: 3, .. })
    ));
    assert!(matches!(
        store
            .read_agent_profile_revision(&ProfileId::new("unknown"), 1)
            .await,
        Err(ProfileError::NotFound { .. })
    ));
    assert_eq!(profile_revisions(&store, &profile_id, None, 1).await, [2]);
    assert_eq!(
        profile_revisions(&store, &profile_id, Some(2), 10).await,
        [1]
    );
    assert!(
        profile_revisions(&store, &profile_id, Some(1), 10)
            .await
            .is_empty()
    );
    assert!(matches!(
        store
            .list_agent_profile_revisions(&ProfileId::new("unknown"), None, 10)
            .await,
        Err(ProfileError::NotFound { .. })
    ));
    assert!(matches!(
        store.create_agent_profile(input("Two"), 30).await,
        Err(ProfileError::AlreadyExists { .. })
    ));

    // A deleted profile is gone, but its revisions are not.
    let access = store_pg::PgAccessStore::new(store.pool().clone());
    let resource = api::ResourceRef::Profile("coder".to_owned());
    let universe = store.config().universe_id;
    assert!(access.resource_exists(universe, &resource).await.unwrap());
    let deleted = store
        .delete_agent_profile(&profile_id, 30)
        .await
        .expect("delete the profile");
    assert_eq!(deleted, second);
    assert!(!access.resource_exists(universe, &resource).await.unwrap());
    assert!(matches!(
        store.read_agent_profile(&profile_id).await,
        Err(ProfileError::NotFound { .. })
    ));
    assert!(matches!(
        store.delete_agent_profile(&profile_id, 40).await,
        Err(ProfileError::NotFound { .. })
    ));
    assert!(store.list_agent_profiles().await.unwrap().is_empty());
    assert_eq!(read(2).await.expect("read a deleted profile"), second);

    // The ID continues its numbering, also if the document is the last one again.
    let third = put("Two", 50).await;
    assert!(third.added);
    assert_eq!(third.profile.revision, 3);
    assert_eq!(third.profile.created_at_ms, 10);
    store
        .delete_agent_profile(&profile_id, 60)
        .await
        .expect("delete the profile again");
    let fourth = store
        .create_agent_profile(input("Four"), 70)
        .await
        .expect("create under a deleted ID");
    assert_eq!(fourth.revision, 4);
    assert_eq!(
        store.list_agent_profiles().await.unwrap(),
        [fourth.summary()]
    );
    assert_eq!(
        profile_revisions(&store, &profile_id, None, 10).await,
        [4, 3, 2, 1]
    );
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Postgres + MinIO env"]
async fn pg_live_profile_savers_take_turns() {
    use api::{AgentProfileInput, ProfileDocument, ProfileId};

    let store = live_store("profile-turns", 1024).await;
    let profile_id = ProfileId::new("busy");
    let saves = (0..8).map(|index| {
        let input = AgentProfileInput {
            profile_id: profile_id.clone(),
            display_name: Some(format!("Name {index}")),
            description: None,
            document: ProfileDocument::default(),
        };
        store.put_agent_profile(input, None, 10)
    });
    let mut revisions = futures_util::future::try_join_all(saves)
        .await
        .expect("every save succeeds")
        .into_iter()
        .map(|saved| saved.profile.revision)
        .collect::<Vec<_>>();
    revisions.sort_unstable();
    assert_eq!(revisions, (1..=8).collect::<Vec<_>>());
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Postgres + MinIO env"]
async fn pg_live_mcp_crud_and_universe_isolation() {
    let left = live_store("mcp-left", 1024).await;
    let right = live_store("mcp-right", 1024).await;
    let server_id = McpServerId::new("crm");

    // Absent record: put creates at revision 1 even with an expected revision.
    let created = left
        .put_server(put_mcp_server("crm", McpServerStatus::Active), Some(7))
        .await
        .expect("create MCP server");
    assert_eq!(created.server_id, server_id);
    assert_eq!(created.revision, 1);
    assert_eq!(created.created_at_ms, 10);
    assert_eq!(created.updated_at_ms, 10);

    assert_eq!(
        left.read_server(&server_id).await.expect("read MCP server"),
        created
    );
    assert!(matches!(
        right.read_server(&server_id).await,
        Err(McpRegistryError::NotFound { server_id }) if server_id.as_str() == "crm"
    ));

    let oauth = left
        .put_server(
            put_oauth_mcp_server("docs", McpServerStatus::NeedsAuthConfig),
            None,
        )
        .await
        .expect("create OAuth MCP server");
    assert!(matches!(
        oauth.auth_policy,
        McpServerAuthPolicy::RequiredOAuth { .. }
    ));

    let active = left
        .list_servers(ListMcpServers {
            status: Some(McpServerStatus::Active),
        })
        .await
        .expect("list active MCP servers");
    assert_eq!(active, vec![created.clone()]);

    left.put_secret(PutSecretRecord {
        secret_id: SecretId::new("authsec_mcp_crm"),
        secret_kind: SECRET_KIND_STATIC_TOKEN.to_owned(),
        value: SecretValue::new("crm-token"),
        created_at_ms: 10,
    })
    .await
    .expect("store MCP bearer secret");
    left.create_credential(CreateCredentialRecord {
        credential_id: CredentialId::new("cred_mcp_crm"),
        provider_id: "static".to_owned(),
        provider_kind: CredentialProviderKind::StaticToken,
        exposure: credentials::CredentialExposure::Brokered,
        created_by: api::Attribution::Local,
        display_name: Some("CRM MCP".to_owned()),
        subject_hint: None,
        scopes: Vec::new(),
        audience: Some("https://crm2.example.com".to_owned()),
        access_token_secret: Some(SecretId::new("authsec_mcp_crm")),
        refresh_token_secret: None,
        oauth_client: None,
        expires_at_ms: None,
        status: CredentialStatus::Active,
        metadata: serde_json::Value::Object(Default::default()),
        created_at_ms: 10,
    })
    .await
    .expect("create MCP bearer credential");

    // Existing record: put replaces the whole document and bumps the revision.
    let mut replacement = put_mcp_server("crm", McpServerStatus::Disabled);
    replacement.server_url = "https://crm2.example.com/mcp".to_owned();
    replacement.description = None;
    replacement.approval = McpApprovalPolicy::Always;
    replacement.auth_policy = McpServerAuthPolicy::OptionalBearer;
    replacement.credential_id = Some(CredentialId::new("cred_mcp_crm"));
    replacement.credential_vault_id = Some(left.config().vault_id);
    replacement.now_ms = created.updated_at_ms + 5;
    let replaced = left
        .put_server(replacement, Some(created.revision))
        .await
        .expect("replace MCP server");
    assert_eq!(replaced.revision, 2);
    assert_eq!(replaced.server_url, "https://crm2.example.com/mcp");
    assert_eq!(replaced.description, None);
    assert_eq!(replaced.approval, McpApprovalPolicy::Always);
    assert_eq!(
        replaced.credential_id,
        Some(CredentialId::new("cred_mcp_crm"))
    );
    assert_eq!(replaced.status, McpServerStatus::Disabled);
    assert_eq!(replaced.display_name, created.display_name);
    assert_eq!(replaced.created_at_ms, created.created_at_ms);
    assert_eq!(replaced.updated_at_ms, created.updated_at_ms + 5);
    assert_eq!(
        left.read_server(&server_id).await.expect("re-read"),
        replaced
    );

    // Stale expected revision on an existing record is a conflict.
    assert!(matches!(
        left.put_server(put_mcp_server("crm", McpServerStatus::Active), Some(1))
            .await,
        Err(McpRegistryError::RevisionConflict {
            expected: 1,
            actual: 2,
            ..
        })
    ));

    // A server cannot select another universe's credential: that universe's own
    // vault is never in this universe's vault list.
    let mut cross_universe = put_mcp_server("foreign", McpServerStatus::Active);
    cross_universe.auth_policy = McpServerAuthPolicy::OptionalBearer;
    cross_universe.credential_id = Some(CredentialId::new("cred_mcp_crm"));
    cross_universe.credential_vault_id = Some(left.config().vault_id);
    assert!(
        matches!(
            right.put_server(cross_universe.clone(), None).await,
            Err(McpRegistryError::InvalidInput { message }) if message.contains("not attached")
        ),
        "MCP credential bindings must stay within the server's vaults"
    );
    // In its own vault the id names nothing.
    cross_universe.credential_vault_id = Some(right.config().vault_id);
    assert!(matches!(
        right.put_server(cross_universe, None).await,
        Err(McpRegistryError::InvalidInput { message }) if message.contains("does not exist")
    ));

    // Universe isolation: the sibling store creates its own record at
    // revision 1 instead of replacing the left store's document.
    let sibling = right
        .put_server(put_mcp_server("crm", McpServerStatus::Active), None)
        .await
        .expect("sibling universe put");
    assert_eq!(sibling.revision, 1);
    assert_eq!(
        left.read_server(&server_id).await.expect("left unchanged"),
        replaced
    );

    let deleted = left
        .delete_server(&server_id)
        .await
        .expect("delete MCP server");
    assert_eq!(deleted, replaced);
    assert!(matches!(
        left.read_server(&server_id).await,
        Err(McpRegistryError::NotFound { server_id }) if server_id.as_str() == "crm"
    ));
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Postgres + MinIO env"]
async fn pg_live_token_sealed_under_the_pre_rename_kind_still_resolves() {
    // Migration 15 relabels v0.7 token credentials to static_token but leaves their
    // secrets under the kind they were sealed with, which is part of the AAD.
    use credentials::{CredentialTokenBroker as _, RegistryTokenBroker, TokenAudience};

    let store = Arc::new(live_store("legacy-token-kind", 1024).await);
    store
        .put_secret(PutSecretRecord {
            secret_id: SecretId::new("authsec_legacy"),
            secret_kind: "auth.static_bearer".to_owned(),
            value: SecretValue::new("legacy-token"),
            created_at_ms: 10,
        })
        .await
        .expect("store a secret under the pre-rename kind");
    store
        .create_credential(CreateCredentialRecord {
            credential_id: CredentialId::new("cred_legacy"),
            provider_id: "static".to_owned(),
            provider_kind: CredentialProviderKind::StaticToken,
            exposure: credentials::CredentialExposure::Brokered,
            created_by: api::Attribution::Local,
            display_name: None,
            subject_hint: None,
            scopes: Vec::new(),
            audience: None,
            access_token_secret: Some(SecretId::new("authsec_legacy")),
            refresh_token_secret: None,
            oauth_client: None,
            expires_at_ms: None,
            status: CredentialStatus::Active,
            metadata: serde_json::Value::Object(Default::default()),
            created_at_ms: 10,
        })
        .await
        .expect("create the relabelled credential");
    let broker = RegistryTokenBroker::new(store.clone(), store.clone(), store.clone());
    let token = broker
        .bearer_token(
            &CredentialId::new("cred_legacy"),
            &TokenAudience::McpResource("https://mcp.example.com/mcp".to_owned()),
        )
        .await
        .expect("the legacy-kind secret resolves");
    assert_eq!(token.expose(), "legacy-token");
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Postgres + MinIO env"]
async fn pg_live_token_credential_update_writes_only_over_the_expected_value() {
    let store = live_store("credential-replace", 1024).await;
    for (secret, value) in [
        ("authsec_replace_old", "old-token"),
        ("authsec_replace_new", "new-token"),
        ("authsec_replace_late", "late-token"),
    ] {
        store
            .put_secret(PutSecretRecord {
                secret_id: SecretId::new(secret),
                secret_kind: SECRET_KIND_STATIC_TOKEN.to_owned(),
                value: SecretValue::new(value),
                created_at_ms: 10,
            })
            .await
            .expect("store secret");
    }
    let credential_id = CredentialId::new("cred_replace");
    store
        .create_credential(CreateCredentialRecord {
            credential_id: credential_id.clone(),
            provider_id: "static".to_owned(),
            provider_kind: CredentialProviderKind::StaticToken,
            exposure: credentials::CredentialExposure::Brokered,
            created_by: api::Attribution::Local,
            display_name: Some("Replaced".to_owned()),
            subject_hint: None,
            scopes: Vec::new(),
            audience: None,
            access_token_secret: Some(SecretId::new("authsec_replace_old")),
            refresh_token_secret: None,
            oauth_client: None,
            expires_at_ms: None,
            status: CredentialStatus::Active,
            metadata: serde_json::Value::Object(Default::default()),
            created_at_ms: 10,
        })
        .await
        .expect("create credential");
    let replacement = |secret: &str| credentials::TokenCredentialUpdate {
        access_token_secret: Some(SecretId::new(secret)),
        display_name: Some("Replaced".to_owned()),
        subject_hint: Some("ops".to_owned()),
        scopes: vec!["read".to_owned(), "write".to_owned()],
        audience: Some("https://api.example.com".to_owned()),
        metadata: serde_json::json!({"owner": "ops"}),
        expires_at_ms: Some(500),
        updated_at_ms: 20,
    };

    let swapped = store
        .update_token_credential(
            &credential_id,
            Some(&SecretId::new("authsec_replace_old")),
            replacement("authsec_replace_new"),
        )
        .await
        .expect("replace")
        .expect("expected value matched");
    assert_eq!(
        swapped.access_token_secret,
        Some(SecretId::new("authsec_replace_new"))
    );
    assert_eq!(swapped.expires_at_ms, Some(500));
    assert_eq!(swapped.display_name.as_deref(), Some("Replaced"));
    assert_eq!(swapped.subject_hint.as_deref(), Some("ops"));
    assert_eq!(swapped.scopes, ["read", "write"]);
    assert_eq!(swapped.audience.as_deref(), Some("https://api.example.com"));
    assert_eq!(swapped.metadata, serde_json::json!({"owner": "ops"}));
    assert_eq!((swapped.created_at_ms, swapped.updated_at_ms), (10, 20));

    // Settings alone change under the value the credential already holds,
    // and unset ones are cleared.
    let mut settings_only = replacement("authsec_replace_new");
    settings_only.display_name = None;
    settings_only.scopes = Vec::new();
    settings_only.metadata = serde_json::Value::Object(Default::default());
    let kept = store
        .update_token_credential(
            &credential_id,
            Some(&SecretId::new("authsec_replace_new")),
            settings_only,
        )
        .await
        .expect("update settings")
        .expect("expected value matched");
    assert_eq!(
        kept.access_token_secret,
        Some(SecretId::new("authsec_replace_new"))
    );
    assert_eq!(kept.display_name, None);
    assert!(kept.scopes.is_empty());

    // The old value is unreferenced and can go; a stale writer changes nothing.
    store
        .delete_secret(&SecretId::new("authsec_replace_old"))
        .await
        .expect("delete replaced value");
    assert!(
        store
            .update_token_credential(
                &credential_id,
                Some(&SecretId::new("authsec_replace_old")),
                replacement("authsec_replace_late"),
            )
            .await
            .expect("replace")
            .is_none()
    );
    let current = store.read_credential(&credential_id).await.expect("read");
    assert_eq!(
        current.access_token_secret,
        Some(SecretId::new("authsec_replace_new"))
    );
    assert_eq!(
        store
            .read_secret(&SecretId::new("authsec_replace_new"))
            .await
            .expect("read new value")
            .1
            .expose(),
        "new-token"
    );
    assert!(matches!(
        store
            .update_token_credential(
                &CredentialId::new("cred_replace_missing"),
                Some(&SecretId::new("authsec_replace_new")),
                replacement("authsec_replace_late"),
            )
            .await,
        Err(CredentialRegistryError::CredentialNotFound { .. })
    ));
    // A writer that saw no value loses against a credential that has one.
    assert!(
        store
            .update_token_credential(&credential_id, None, replacement("authsec_replace_late"))
            .await
            .expect("replace")
            .is_none()
    );

    // A credential created without a value: its settings change while it
    // has none, its first value is set over none, and a second writer that
    // also saw none then loses.
    let unset_id = CredentialId::new("cred_replace_unset");
    store
        .create_credential(CreateCredentialRecord {
            credential_id: unset_id.clone(),
            provider_id: "static".to_owned(),
            provider_kind: CredentialProviderKind::StaticToken,
            exposure: credentials::CredentialExposure::Brokered,
            created_by: api::Attribution::Local,
            display_name: None,
            subject_hint: None,
            scopes: Vec::new(),
            audience: None,
            access_token_secret: None,
            refresh_token_secret: None,
            oauth_client: None,
            expires_at_ms: None,
            status: CredentialStatus::Active,
            metadata: serde_json::Value::Object(Default::default()),
            created_at_ms: 10,
        })
        .await
        .expect("create a credential without a value");
    let renamed = store
        .update_token_credential(
            &unset_id,
            None,
            credentials::TokenCredentialUpdate {
                access_token_secret: None,
                ..replacement("authsec_replace_late")
            },
        )
        .await
        .expect("update settings")
        .expect("still without a value");
    assert_eq!(renamed.access_token_secret, None);
    assert_eq!(renamed.display_name.as_deref(), Some("Replaced"));
    let set = store
        .update_token_credential(&unset_id, None, replacement("authsec_replace_late"))
        .await
        .expect("set the first value")
        .expect("still without a value");
    assert_eq!(
        set.access_token_secret,
        Some(SecretId::new("authsec_replace_late"))
    );
    assert!(
        store
            .update_token_credential(&unset_id, None, replacement("authsec_replace_old"))
            .await
            .expect("set again")
            .is_none()
    );
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Postgres + MinIO env"]
async fn pg_live_mcp_server_headers_round_trip_and_hold_their_credentials() {
    let store = live_store("mcp-headers", 1024).await;
    let server_id = McpServerId::new("gateway");

    store
        .put_secret(PutSecretRecord {
            secret_id: SecretId::new("authsec_upstream"),
            secret_kind: SECRET_KIND_STATIC_TOKEN.to_owned(),
            value: SecretValue::new("upstream-token"),
            created_at_ms: 10,
        })
        .await
        .expect("store header secret");
    let credential_id = CredentialId::new("cred_upstream");
    store
        .create_credential(CreateCredentialRecord {
            credential_id: credential_id.clone(),
            provider_id: "static".to_owned(),
            provider_kind: CredentialProviderKind::StaticToken,
            exposure: credentials::CredentialExposure::Brokered,
            created_by: api::Attribution::Local,
            display_name: Some("Upstream".to_owned()),
            subject_hint: None,
            scopes: Vec::new(),
            audience: None,
            access_token_secret: Some(SecretId::new("authsec_upstream")),
            refresh_token_secret: None,
            oauth_client: None,
            expires_at_ms: None,
            status: CredentialStatus::Active,
            metadata: serde_json::Value::Object(Default::default()),
            created_at_ms: 10,
        })
        .await
        .expect("create header credential");

    let mut input = put_mcp_server("gateway", McpServerStatus::Active);
    input.execution = mcp::McpExecution::Runtime;
    input.headers.insert(
        "x-upstream-url".to_owned(),
        credentials::RequestHeaderValue::Literal {
            value: "https://tracker.example.com".to_owned(),
        },
    );
    input.headers.insert(
        "x-upstream-token".to_owned(),
        credentials::RequestHeaderValue::Credential {
            credential_id: credential_id.clone(),
            vault_id: Some(store.config().vault_id),
        },
    );
    let created = store
        .put_server(input.clone(), None)
        .await
        .expect("create server with headers");
    assert_eq!(created.headers, input.headers);
    assert_eq!(store.read_server(&server_id).await.expect("read"), created);
    let listed = store
        .list_servers(ListMcpServers::default())
        .await
        .expect("list");
    assert_eq!(listed, vec![created.clone()]);

    // A credential held by a header cannot be deleted.
    assert!(
        store.delete_credential(&credential_id).await.is_err(),
        "a credential referenced by a header must not be deletable"
    );

    // A header naming a credential that does not exist is refused whole.
    let mut unknown = input.clone();
    unknown.headers.insert(
        "x-other-token".to_owned(),
        credentials::RequestHeaderValue::Credential {
            credential_id: CredentialId::new("cred_missing"),
            vault_id: Some(store.config().vault_id),
        },
    );
    assert!(matches!(
        store.put_server(unknown, None).await,
        Err(McpRegistryError::InvalidInput { .. })
    ));
    assert_eq!(
        store.read_server(&server_id).await.expect("unchanged"),
        created
    );

    // The table itself refuses a plain value under a name that carries a
    // secret, whatever wrote the row.
    let plain_secret = sqlx::query(
        "INSERT INTO mcp_server_headers (universe_id, server_id, name, literal_value)
         VALUES ($1, $2, 'x-api-key', 'sk-plain')",
    )
    .bind(store.config().universe_id)
    .bind(server_id.as_str())
    .execute(store.pool())
    .await;
    assert!(plain_secret.is_err());

    // Replacement replaces the header set.
    let mut replacement = input;
    replacement.headers.remove("x-upstream-token");
    replacement.now_ms = 20;
    let replaced = store
        .put_server(replacement, Some(created.revision))
        .await
        .expect("replace headers");
    assert_eq!(replaced.revision, 2);
    assert_eq!(
        replaced.headers.keys().collect::<Vec<_>>(),
        vec!["x-upstream-url"]
    );

    // With no header holding it, the credential can go; deleting the server
    // removes its headers.
    store
        .delete_credential(&credential_id)
        .await
        .expect("delete credential");
    let deleted = store.delete_server(&server_id).await.expect("delete");
    assert_eq!(deleted, replaced);
    let remaining: i64 =
        sqlx::query_scalar("SELECT count(*) FROM mcp_server_headers WHERE universe_id = $1")
            .bind(store.config().universe_id)
            .fetch_one(store.pool())
            .await
            .expect("count header rows");
    assert_eq!(remaining, 0);
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Postgres + MinIO env"]
async fn pg_live_credentials_secrets_are_encrypted_and_universe_scoped() {
    let left = live_store("auth-left", 1024).await;
    let right = live_store("auth-right", 1024).await;
    let secret_id = SecretId::new("authsec_crm");
    let token = "live-test-bearer-token-12345";

    left.put_secret(PutSecretRecord {
        secret_id: secret_id.clone(),
        secret_kind: SECRET_KIND_STATIC_TOKEN.to_owned(),
        value: SecretValue::new(token),
        created_at_ms: 10,
    })
    .await
    .expect("put secret");

    assert!(matches!(
        left.put_secret(PutSecretRecord {
            secret_id: secret_id.clone(),
            secret_kind: SECRET_KIND_STATIC_TOKEN.to_owned(),
            value: SecretValue::new(token),
            created_at_ms: 11,
        })
        .await,
        Err(CredentialRegistryError::SecretAlreadyExists { .. })
    ));

    let (meta, value) = left.read_secret(&secret_id).await.expect("read secret");
    assert_eq!(meta.secret_kind, SECRET_KIND_STATIC_TOKEN);
    assert_eq!(value.expose(), token);

    let row = sqlx::query(
        "SELECT ciphertext FROM credentials_secrets WHERE vault_id = $1 AND secret_id = $2",
    )
    .bind(left.config().vault_id)
    .bind(secret_id.as_str())
    .fetch_one(left.pool())
    .await
    .expect("read raw secret row");
    let ciphertext: Vec<u8> = row.try_get("ciphertext").expect("decode ciphertext");
    assert!(
        !ciphertext
            .windows(token.len())
            .any(|window| window == token.as_bytes()),
        "ciphertext must not contain the plaintext token"
    );

    assert!(matches!(
        right.read_secret(&secret_id).await,
        Err(CredentialRegistryError::SecretNotFound { .. })
    ));

    let wrong_key_store = PgStore::with_object_store(
        left.pool().clone(),
        live_object_store(),
        left.config()
            .clone()
            .with_secrets_master_key(random_master_key()),
    );
    assert!(matches!(
        wrong_key_store.read_secret(&secret_id).await,
        Err(CredentialRegistryError::Store { .. })
    ));

    left.delete_secret(&secret_id).await.expect("delete secret");
    assert!(matches!(
        left.read_secret(&secret_id).await,
        Err(CredentialRegistryError::SecretNotFound { .. })
    ));
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Postgres + MinIO env"]
async fn pg_live_credentials_crud_and_status_updates() {
    let store = live_store("auth-credentials", 1024).await;
    let credential_id = CredentialId::new("cred_crm");

    let created = store
        .create_credential(CreateCredentialRecord {
            credential_id: credential_id.clone(),
            provider_id: "static".to_owned(),
            provider_kind: CredentialProviderKind::StaticToken,
            exposure: credentials::CredentialExposure::Brokered,
            created_by: api::Attribution::Local,
            display_name: Some("CRM token".to_owned()),
            subject_hint: None,
            scopes: vec!["contacts.read".to_owned()],
            audience: Some("https://crm.example.com/mcp".to_owned()),
            access_token_secret: Some(SecretId::new("authsec_crm")),
            refresh_token_secret: None,
            oauth_client: None,
            expires_at_ms: None,
            status: CredentialStatus::Active,
            metadata: serde_json::Value::Object(Default::default()),
            created_at_ms: 10,
        })
        .await
        .expect("create credential");
    assert_eq!(created.updated_at_ms, created.created_at_ms);

    assert!(matches!(
        store
            .create_credential(CreateCredentialRecord {
                created_at_ms: 11,
                ..CreateCredentialRecord {
                    credential_id: credential_id.clone(),
                    provider_id: "static".to_owned(),
                    provider_kind: CredentialProviderKind::StaticToken,
                    exposure: credentials::CredentialExposure::Brokered,
                    created_by: api::Attribution::Local,
                    display_name: None,
                    subject_hint: None,
                    scopes: Vec::new(),
                    audience: None,
                    access_token_secret: None,
                    refresh_token_secret: None,
                    oauth_client: None,
                    expires_at_ms: None,
                    status: CredentialStatus::Active,
                    metadata: serde_json::Value::Object(Default::default()),
                    created_at_ms: 11,
                }
            })
            .await,
        Err(CredentialRegistryError::CredentialAlreadyExists { .. })
    ));

    assert_eq!(
        store
            .read_credential(&credential_id)
            .await
            .expect("read credential"),
        created
    );
    assert_eq!(
        store
            .list_credentials(ListCredentials {
                status: Some(CredentialStatus::Active),
            })
            .await
            .expect("list active credentials"),
        vec![created.clone()]
    );

    let revoked = store
        .update_credential_status(&credential_id, CredentialStatus::Revoked, 20)
        .await
        .expect("revoke credential");
    assert_eq!(revoked.status, CredentialStatus::Revoked);
    assert_eq!(revoked.updated_at_ms, 20);
    assert!(
        store
            .list_credentials(ListCredentials {
                status: Some(CredentialStatus::Active),
            })
            .await
            .expect("list active credentials after revoke")
            .is_empty()
    );

    let deleted = store
        .delete_credential(&credential_id)
        .await
        .expect("delete credential");
    assert_eq!(deleted.credential_id, credential_id);
    assert!(matches!(
        store.read_credential(&credential_id).await,
        Err(CredentialRegistryError::CredentialNotFound { .. })
    ));
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Postgres + MinIO env"]
async fn pg_live_oauth_clients_crud() {
    let store = live_store("oauth-clients", 1024).await;
    let client_id = OAuthClientId::new("crm");

    let created = store
        .create_oauth_client(create_oauth_client_record(&client_id))
        .await
        .expect("create oauth client");
    assert_eq!(created.updated_at_ms, created.created_at_ms);
    assert_eq!(
        created.token_endpoint_auth_method,
        TokenEndpointAuthMethod::None
    );

    assert!(matches!(
        store
            .create_oauth_client(create_oauth_client_record(&client_id))
            .await,
        Err(CredentialRegistryError::ClientAlreadyExists { .. })
    ));

    assert_eq!(
        store
            .read_oauth_client(&client_id)
            .await
            .expect("read oauth client"),
        created
    );
    assert_eq!(
        store
            .list_oauth_clients()
            .await
            .expect("list oauth clients"),
        vec![created.clone()]
    );

    let deleted = store
        .delete_oauth_client(&client_id)
        .await
        .expect("delete oauth client");
    assert_eq!(deleted.client_id, client_id);
    assert!(matches!(
        store.read_oauth_client(&client_id).await,
        Err(CredentialRegistryError::ClientNotFound { .. })
    ));
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Postgres + MinIO env"]
async fn pg_live_credential_refresh_updates_token_refs_and_lock_serializes() {
    let store = Arc::new(live_store("credential-refresh", 1024).await);
    let credential_id = CredentialId::new("cred_refresh_live");
    store
        .create_credential(CreateCredentialRecord {
            credential_id: credential_id.clone(),
            provider_id: "crm".to_owned(),
            provider_kind: CredentialProviderKind::McpOAuth,
            exposure: credentials::CredentialExposure::Brokered,
            created_by: api::Attribution::Local,
            display_name: None,
            subject_hint: None,
            scopes: Vec::new(),
            audience: Some("https://crm.example.com/mcp".to_owned()),
            access_token_secret: Some(SecretId::new("authsec_old_access")),
            refresh_token_secret: Some(SecretId::new("authsec_old_refresh")),
            oauth_client: Some(OAuthClientId::new("crm")),
            expires_at_ms: Some(1_000),
            status: CredentialStatus::Active,
            metadata: serde_json::Value::Object(Default::default()),
            created_at_ms: 10,
        })
        .await
        .expect("create oauth credential");

    let refreshed = store
        .record_credential_refresh(
            &credential_id,
            CredentialTokenRefresh {
                access_token_secret: SecretId::new("authsec_new_access"),
                refresh_token_secret: None,
                expires_at_ms: Some(5_000),
                updated_at_ms: 2_000,
            },
        )
        .await
        .expect("record refresh without rotation");
    assert_eq!(
        refreshed.access_token_secret,
        Some(SecretId::new("authsec_new_access"))
    );
    // No rotation: the refresh token reference is preserved.
    assert_eq!(
        refreshed.refresh_token_secret,
        Some(SecretId::new("authsec_old_refresh"))
    );
    assert_eq!(refreshed.expires_at_ms, Some(5_000));

    let rotated = store
        .record_credential_refresh(
            &credential_id,
            CredentialTokenRefresh {
                access_token_secret: SecretId::new("authsec_newer_access"),
                refresh_token_secret: Some(SecretId::new("authsec_new_refresh")),
                expires_at_ms: Some(9_000),
                updated_at_ms: 3_000,
            },
        )
        .await
        .expect("record refresh with rotation");
    assert_eq!(
        rotated.refresh_token_secret,
        Some(SecretId::new("authsec_new_refresh"))
    );

    // The advisory lock serializes concurrent holders for the same credential.
    let guard = store
        .lock_credential(&credential_id)
        .await
        .expect("first lock");
    let contender_store = store.clone();
    let contender_credential = credential_id.clone();
    let contender = tokio::spawn(async move {
        contender_store
            .lock_credential(&contender_credential)
            .await
            .map(|_| ())
    });
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert!(!contender.is_finished(), "advisory lock must block");
    drop(guard);
    contender
        .await
        .expect("join contender")
        .expect("second lock after release");
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Postgres + MinIO env"]
async fn pg_live_credentials_providers_crud_and_credential_fk() {
    use credentials::{
        CreateCredentialProviderRecord, CredentialProviderConfig, CredentialProviderId,
        CredentialProviderStatus, CredentialProviderStore, GitHubAppConfig,
        SECRET_KIND_GITHUB_APP_PRIVATE_KEY,
    };

    let store = live_store("auth-providers", 1024).await;
    let provider_id = CredentialProviderId::new("lightspeed-github");
    let key_secret = SecretId::new("authsec_github_key_live");
    store
        .put_secret(PutSecretRecord {
            secret_id: key_secret.clone(),
            secret_kind: SECRET_KIND_GITHUB_APP_PRIVATE_KEY.to_owned(),
            value: SecretValue::new(
                "-----BEGIN RSA PRIVATE KEY-----\ntest\n-----END RSA PRIVATE KEY-----",
            ),
            created_at_ms: 10,
        })
        .await
        .expect("put app key secret");

    let created = store
        .create_credential_provider(CreateCredentialProviderRecord {
            provider_id: provider_id.clone(),
            display_name: Some("Lightspeed GitHub App".to_owned()),
            config: CredentialProviderConfig::GitHubApp(GitHubAppConfig {
                app_id: "12345".to_owned(),
                api_base_url: "https://api.github.com".to_owned(),
            }),
            credential_secret: Some(key_secret.clone()),
            status: CredentialProviderStatus::Active,
            bindable: None,
            created_at_ms: 10,
        })
        .await
        .expect("create provider");
    assert_eq!(created.provider_kind, CredentialProviderKind::GitHubApp);

    assert!(matches!(
        store
            .create_credential_provider(CreateCredentialProviderRecord {
                provider_id: provider_id.clone(),
                display_name: None,
                config: CredentialProviderConfig::GitHubApp(GitHubAppConfig {
                    app_id: "12345".to_owned(),
                    api_base_url: "https://api.github.com".to_owned(),
                }),
                credential_secret: Some(key_secret.clone()),
                status: CredentialProviderStatus::Active,
                bindable: None,
                created_at_ms: 11,
            })
            .await,
        Err(CredentialRegistryError::ProviderAlreadyExists { .. })
    ));

    assert_eq!(
        store
            .read_credential_provider(&provider_id)
            .await
            .expect("read provider"),
        created
    );
    assert_eq!(
        store
            .list_credential_providers()
            .await
            .expect("list providers"),
        vec![created.clone()]
    );

    // Referential integrity: the credential secret cannot be deleted while
    // the provider references it.
    assert!(matches!(
        store.delete_secret(&key_secret).await,
        Err(CredentialRegistryError::Store { .. })
    ));

    let deleted = store
        .delete_credential_provider(&provider_id)
        .await
        .expect("delete provider");
    assert_eq!(deleted.provider_id, provider_id);
    // After the provider is gone the secret is deletable.
    store
        .delete_secret(&key_secret)
        .await
        .expect("delete app key secret after provider");
    assert!(matches!(
        store.read_credential_provider(&provider_id).await,
        Err(CredentialRegistryError::ProviderNotFound { .. })
    ));
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Postgres + MinIO env"]
async fn pg_live_credentials_provider_headers_round_trip_and_hold_their_credentials() {
    use credentials::{
        CreateCredentialProviderRecord, CredentialProviderConfig, CredentialProviderId,
        CredentialProviderStatus, CredentialProviderStore, ModelEndpointConfig,
        ModelEndpointOnlyConfig, RequestHeaderValue,
    };

    let store = live_store("auth-provider-headers", 1024).await;
    let provider_id = CredentialProviderId::new("model:router");

    store
        .put_secret(PutSecretRecord {
            secret_id: SecretId::new("authsec_router"),
            secret_kind: SECRET_KIND_STATIC_TOKEN.to_owned(),
            value: SecretValue::new("router-token"),
            created_at_ms: 10,
        })
        .await
        .expect("store header secret");
    let credential_id = CredentialId::new("cred_router");
    store
        .create_credential(CreateCredentialRecord {
            credential_id: credential_id.clone(),
            provider_id: "static".to_owned(),
            provider_kind: CredentialProviderKind::StaticToken,
            exposure: credentials::CredentialExposure::Brokered,
            created_by: api::Attribution::Local,
            display_name: Some("Router".to_owned()),
            subject_hint: None,
            scopes: Vec::new(),
            audience: None,
            access_token_secret: Some(SecretId::new("authsec_router")),
            refresh_token_secret: None,
            oauth_client: None,
            expires_at_ms: None,
            status: CredentialStatus::Active,
            metadata: serde_json::Value::Object(Default::default()),
            created_at_ms: 10,
        })
        .await
        .expect("create header credential");

    let endpoint = |headers| {
        CredentialProviderConfig::ModelEndpoint(ModelEndpointOnlyConfig {
            endpoint: ModelEndpointConfig {
                base_url: "https://router.example/v1".to_owned(),
                headers,
                api_kinds: vec!["openai:completions".to_owned()],
            },
        })
    };
    let literal = (
        "x-title".to_owned(),
        RequestHeaderValue::Literal {
            value: "Lightspeed".to_owned(),
        },
    );
    let credential = (
        "x-api-key".to_owned(),
        RequestHeaderValue::Credential {
            credential_id: credential_id.clone(),
            vault_id: None,
        },
    );
    let config = endpoint([literal.clone(), credential.clone()].into());
    let created = store
        .create_credential_provider(CreateCredentialProviderRecord {
            provider_id: provider_id.clone(),
            display_name: Some("Router".to_owned()),
            config: config.clone(),
            credential_secret: None,
            status: CredentialProviderStatus::Active,
            bindable: None,
            created_at_ms: 10,
        })
        .await
        .expect("create provider with headers");
    assert!(created.bindable, "a universe's own vault binds by default");
    assert_eq!(created.config, config);
    assert_eq!(
        store
            .read_credential_provider(&provider_id)
            .await
            .expect("read"),
        created
    );
    assert_eq!(
        store.list_credential_providers().await.expect("list"),
        vec![created.clone()]
    );

    // Headers are rows; the stored document carries none, so a credential
    // reference is always held by the foreign key.
    let document: serde_json::Value = sqlx::query_scalar(
        "SELECT config_json FROM credentials_providers WHERE vault_id = $1 AND provider_id = $2",
    )
    .bind(store.config().vault_id)
    .bind(provider_id.as_str())
    .fetch_one(store.pool())
    .await
    .expect("read stored document");
    assert!(document["endpoint"].get("headers").is_none());

    // A credential held by a header cannot be deleted.
    assert!(
        store.delete_credential(&credential_id).await.is_err(),
        "a credential referenced by a header must not be deletable"
    );

    // A header naming a credential that does not exist is refused whole.
    let mut unknown = created.clone();
    unknown.config = endpoint(
        [
            literal.clone(),
            credential,
            (
                "x-other-token".to_owned(),
                RequestHeaderValue::Credential {
                    credential_id: CredentialId::new("cred_missing"),
                    vault_id: None,
                },
            ),
        ]
        .into(),
    );
    unknown.updated_at_ms = 15;
    assert!(matches!(
        store
            .replace_credential_provider(unknown.clone().into(), None)
            .await,
        Err(CredentialRegistryError::InvalidInput { .. })
    ));
    // A model endpoint header's credential is always in the provider's vault;
    // naming a vault is refused.
    let mut in_vault = unknown;
    in_vault.config = endpoint(
        [(
            "x-api-key".to_owned(),
            RequestHeaderValue::Credential {
                credential_id: credential_id.clone(),
                vault_id: Some(store.config().vault_id),
            },
        )]
        .into(),
    );
    assert!(matches!(
        store
            .replace_credential_provider(in_vault.into(), None)
            .await,
        Err(CredentialRegistryError::InvalidInput { .. })
    ));
    assert_eq!(
        store
            .read_credential_provider(&provider_id)
            .await
            .expect("unchanged"),
        created
    );

    // The table itself refuses a plain value under a name that carries a
    // secret, whatever wrote the row.
    let plain_secret = sqlx::query(
        "INSERT INTO credentials_provider_headers (vault_id, provider_id, name, literal_value)
         VALUES ($1, $2, 'api-key', 'sk-plain')",
    )
    .bind(store.config().vault_id)
    .bind(provider_id.as_str())
    .execute(store.pool())
    .await;
    assert!(plain_secret.is_err());

    // Replacement replaces the header set.
    let mut replacement = created.clone();
    replacement.config = endpoint([literal].into());
    replacement.updated_at_ms = 20;
    let replaced = store
        .replace_credential_provider(replacement.into(), None)
        .await
        .expect("replace headers")
        .expect("guard matches");
    assert_eq!(
        replaced
            .config
            .model_endpoint()
            .expect("endpoint")
            .headers
            .keys()
            .collect::<Vec<_>>(),
        vec!["x-title"]
    );

    // With no header holding it, the credential can go; deleting the provider
    // removes its headers.
    store
        .delete_credential(&credential_id)
        .await
        .expect("delete credential");
    let deleted = store
        .delete_credential_provider(&provider_id)
        .await
        .expect("delete");
    assert_eq!(deleted, replaced);
    let remaining: i64 =
        sqlx::query_scalar("SELECT count(*) FROM credentials_provider_headers WHERE vault_id = $1")
            .bind(store.config().vault_id)
            .fetch_one(store.pool())
            .await
            .expect("count header rows");
    assert_eq!(remaining, 0);
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Postgres + MinIO env"]
async fn pg_live_credential_metadata_round_trips() {
    let store = live_store("credential-metadata", 1024).await;
    let credential_id = CredentialId::new("cred_install_live");

    let created = store
        .create_credential(CreateCredentialRecord {
            credential_id: credential_id.clone(),
            provider_id: "lightspeed-github".to_owned(),
            provider_kind: CredentialProviderKind::GitHubApp,
            exposure: credentials::CredentialExposure::Brokered,
            created_by: api::Attribution::Local,
            display_name: None,
            subject_hint: Some("acme".to_owned()),
            scopes: Vec::new(),
            audience: Some("https://api.github.com".to_owned()),
            access_token_secret: None,
            refresh_token_secret: None,
            oauth_client: None,
            expires_at_ms: None,
            status: CredentialStatus::Active,
            metadata: serde_json::json!({
                "installation_id": 678,
                "account_login": "acme",
                "permissions": {"contents": "read"},
            }),
            created_at_ms: 10,
        })
        .await
        .expect("create installation credential");

    assert_eq!(created.metadata["installation_id"], 678);
    let read = store
        .read_credential(&credential_id)
        .await
        .expect("read credential");
    assert_eq!(read.metadata, created.metadata);
}

fn create_oauth_client_record(client_id: &OAuthClientId) -> CreateOAuthClientRecord {
    CreateOAuthClientRecord {
        client_id: client_id.clone(),
        provider_id: "crm".to_owned(),
        provider_kind: CredentialProviderKind::McpOAuth,
        display_name: Some("CRM".to_owned()),
        authorization_endpoint: "https://as.example.com/authorize".to_owned(),
        token_endpoint: "https://as.example.com/token".to_owned(),
        remote_client_id: "client-live-1".to_owned(),
        client_secret: None,
        token_endpoint_auth_method: TokenEndpointAuthMethod::None,
        scopes_default: vec!["contacts.read".to_owned()],
        audience: Some("https://crm.example.com/mcp".to_owned()),
        authorization_server_issuer: Some("https://as.example.com".to_owned()),
        authorization_response_iss_parameter_supported: true,
        authorization_server_scopes_supported: vec!["contacts.read".to_owned()],
        created_at_ms: 10,
    }
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Postgres env"]
async fn pg_live_environment_network_and_plain_variables_round_trip() {
    use environments::{
        ChangeEnvironmentNetwork, DestinationName, EnvironmentDestinationDraft,
        EnvironmentNetworkDraft, EnvironmentNetworkStore, EnvironmentVariableDelivery,
        EnvironmentVariableDraft, EnvironmentVariableSource, EnvironmentVariableStore,
        NetworkAccess, NetworkHost, NetworkObservation, ObservedTarget, OpenEnvironment,
        PutEnvironmentVariables, RecordTargetObservation, ScheduleNetworkAttempt, TargetPhase,
    };

    let store = live_store("environment-network", 1024).await;
    let provider_id = bound_test_provider(&store, "network-provider").await;
    let environment_id = EnvironmentId::new("network-env");
    let destination = |name: &str, host: &str, ports: &[u16]| {
        (
            DestinationName::new(name).unwrap(),
            EnvironmentDestinationDraft {
                host: NetworkHost::new(host).unwrap(),
                ports: ports.to_vec(),
                description: Some("Ledger, read only".to_owned()),
                metadata: [("portal".to_owned(), "ledger".to_owned())].into(),
            },
        )
    };
    let plain = |value: &str| EnvironmentVariableDraft {
        source: EnvironmentVariableSource::Value {
            value: value.to_owned(),
        },
        delivery: EnvironmentVariableDelivery::File,
        description: Some("Where the client looks for its settings".to_owned()),
        metadata: [("portal".to_owned(), "ledger".to_owned())].into(),
    };
    let request = CreateEnvironment {
        variables: [("TNS_NAMES".to_owned(), plain("LEDGER = (...)"))].into(),
        network: Some(EnvironmentNetworkDraft {
            access: NetworkAccess::Restricted,
            destinations: [destination("ledger", "ledger-db.internal", &[1521, 1522])].into(),
        }),
        ..create_environment(&provider_id, "network-request", "network-env", 3)
    };
    store
        .create_environment(request.clone())
        .await
        .expect("create environment");

    // Both are there with the environment, and a retry leaves them alone.
    let variables = store
        .list_variables(&environment_id)
        .await
        .expect("variables");
    assert_eq!(variables, request.variable_records().unwrap());
    let network = store.read_network(&environment_id).await.expect("network");
    assert_eq!(network, request.network_record().unwrap().unwrap());
    store
        .put_variables(PutEnvironmentVariables {
            environment_id: environment_id.clone(),
            variables: [("TNS_NAMES".to_owned(), plain("changed"))].into(),
            create_only: false,
            at_ms: 4,
        })
        .await
        .expect("change variable");
    store.create_environment(request).await.expect("retry");
    assert_eq!(
        store.list_variables(&environment_id).await.unwrap()[0].source,
        plain("changed").source
    );

    // Creating a name that exists is refused and writes nothing.
    assert!(matches!(
        store
            .put_variables(PutEnvironmentVariables {
                environment_id: environment_id.clone(),
                variables: [
                    ("A_NEW_ONE".to_owned(), plain("x")),
                    ("TNS_NAMES".to_owned(), plain("x")),
                ]
                .into(),
                create_only: true,
                at_ms: 5,
            })
            .await,
        Err(EnvironmentRegistryError::AlreadyExists { .. })
    ));
    assert_eq!(
        store.list_variables(&environment_id).await.unwrap().len(),
        1
    );

    // The creation of the machine carries the network until it is open.
    assert!(store.list_network_work(1_000, 10).await.unwrap().is_empty());
    let observe = |revision: Option<u64>, at_ms: i64| RecordTargetObservation {
        environment_id: environment_id.clone(),
        provider_target_id: Some(ProviderTargetId::new("network-pod").unwrap()),
        observed: ObservedTarget {
            phase: TargetPhase::Active,
            power: None,
            message: None,
            mounts: Vec::new(),
            network: revision.map(|revision| NetworkObservation {
                revision,
                access: NetworkAccess::Restricted,
                destinations: Vec::new(),
            }),
            observed_at_ms: at_ms,
        },
        public_endpoint: None,
        ingress_access: None,
        observed_at_ms: at_ms,
    };
    store
        .record_target_observation(observe(None, 10))
        .await
        .expect("observe");
    store
        .open_environment(OpenEnvironment {
            environment_id: environment_id.clone(),
            daemon_build: test_build("0.5.0"),
            at_ms: 11,
        })
        .await
        .expect("open");
    let work = store.list_network_work(1_000, 10).await.unwrap();
    assert_eq!(work.len(), 1);
    assert_eq!(work[0].daemon_build, Some(test_build("0.5.0")));
    assert!(
        store_pg::list_universes_with_environment_work(store.pool(), 1_000)
            .await
            .unwrap()
            .contains(&store.config().universe_id)
    );
    store
        .schedule_network_attempt(ScheduleNetworkAttempt {
            environment_id: environment_id.clone(),
            revision: 1,
            next_attempt_at_ms: Some(2_000),
            attempts: 3,
            message: Some("the provider did not answer".to_owned()),
        })
        .await
        .expect("schedule");
    assert!(store.list_network_work(1_000, 10).await.unwrap().is_empty());
    let settled = store
        .record_target_observation(observe(Some(1), 12))
        .await
        .expect("report");
    assert_eq!(settled.reported_network().unwrap().revision, 1);
    let network = store.read_network(&environment_id).await.unwrap();
    assert_eq!(
        (
            network.next_attempt_at_ms,
            network.attempts,
            network.message
        ),
        (None, 0, None)
    );

    // A change replaces, adds and removes by name.
    let change = |at_ms| ChangeEnvironmentNetwork {
        environment_id: environment_id.clone(),
        access: None,
        put: Default::default(),
        create_only: false,
        remove: Default::default(),
        at_ms,
    };
    store
        .change_network(ChangeEnvironmentNetwork {
            put: [
                destination("ledger", "ledger-db.internal", &[1521]),
                destination("office", "10.20.0.0/16", &[]),
            ]
            .into(),
            ..change(20)
        })
        .await
        .expect("change");
    let removed = store
        .change_network(ChangeEnvironmentNetwork {
            remove: [DestinationName::new("office").unwrap()].into(),
            ..change(21)
        })
        .await
        .expect("remove");
    assert_eq!(removed, store.read_network(&environment_id).await.unwrap());
    assert_eq!((removed.revision, removed.destinations.len()), (3, 1));
    let ledger = &removed.destinations[&DestinationName::new("ledger").unwrap()];
    assert_eq!((ledger.created_at_ms, ledger.updated_at_ms), (3, 20));
    assert_eq!(ledger.ports, [1521]);

    // An environment that is gone takes both with it, and refuses changes.
    delete_fixture_universe(&store).await;
    assert!(matches!(
        store.read_network(&environment_id).await,
        Err(EnvironmentRegistryError::NotFound { .. })
    ));
    assert!(
        store
            .list_variables(&environment_id)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Postgres env"]
async fn pg_live_environment_variables_round_trip() {
    use environments::{EnvironmentVariableSource, EnvironmentVariableStore};

    let store = live_store("environment-credentials", 1024).await;
    let provider_id = bound_test_provider(&store, "cred-provider").await;
    let environment_id = EnvironmentId::new("cred-env");
    store
        .create_environment(create_environment(
            &provider_id,
            "cred-request",
            "cred-env",
            3,
        ))
        .await
        .expect("create environment");

    // Two stored-secret credentials carrying metadata. They are retrievable, as
    // every credential bound into an environment is.
    for (credential_id, kind, provider) in [
        (
            "cred_registry",
            CredentialProviderKind::StaticToken,
            "openai",
        ),
        (
            "cred_deploy",
            CredentialProviderKind::StaticToken,
            "anthropic",
        ),
    ] {
        store
            .create_credential(CreateCredentialRecord {
                credential_id: CredentialId::new(credential_id),
                provider_id: provider.to_owned(),
                provider_kind: kind,
                exposure: credentials::CredentialExposure::Retrievable,
                created_by: api::Attribution::Local,
                display_name: None,
                subject_hint: None,
                scopes: Vec::new(),
                audience: None,
                access_token_secret: Some(SecretId::new(format!("{credential_id}_access"))),
                refresh_token_secret: None,
                oauth_client: None,
                expires_at_ms: None,
                status: CredentialStatus::Active,
                metadata: serde_json::json!({ "purpose": "ci" }),
                created_at_ms: 4,
            })
            .await
            .expect("create credential");
    }

    let bound = store
        .put_variables(secret_variable(
            environment_id.clone(),
            "REGISTRY_TOKEN",
            EnvironmentVariableSource::Credential {
                credential_id: CredentialId::new("cred_registry"),
                vault_id: store.config().vault_id,
            },
            5,
        ))
        .await
        .expect("bind registry credential");
    assert_eq!(
        bound[0].source,
        EnvironmentVariableSource::Credential {
            credential_id: CredentialId::new("cred_registry"),
            vault_id: store.config().vault_id,
        }
    );
    store
        .put_variables(secret_variable(
            environment_id.clone(),
            "DEPLOY_TOKEN",
            EnvironmentVariableSource::Credential {
                credential_id: CredentialId::new("cred_deploy"),
                vault_id: store.config().vault_id,
            },
            6,
        ))
        .await
        .expect("bind deploy credential");

    // Rebinding the same name replaces the source.
    let replaced = store
        .put_variables(secret_variable(
            environment_id.clone(),
            "REGISTRY_TOKEN",
            EnvironmentVariableSource::Credential {
                credential_id: CredentialId::new("cred_deploy"),
                vault_id: store.config().vault_id,
            },
            7,
        ))
        .await
        .expect("rebind to another credential");
    assert_eq!(
        replaced[0].source,
        EnvironmentVariableSource::Credential {
            credential_id: CredentialId::new("cred_deploy"),
            vault_id: store.config().vault_id,
        }
    );

    let listed = EnvironmentVariableStore::list_variables(&store, &environment_id)
        .await
        .expect("list credentials");
    assert_eq!(
        listed.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
        vec!["DEPLOY_TOKEN", "REGISTRY_TOKEN"]
    );

    // A source must be in the vault it names, and the vault must be one of
    // the universe's.
    let refused = |source| secret_variable(environment_id.clone(), "REFUSED", source, 8);
    assert!(matches!(
        store
            .put_variables(refused(EnvironmentVariableSource::Credential {
                credential_id: CredentialId::new("cred_missing"),
                vault_id: store.config().vault_id,
            }))
            .await,
        Err(EnvironmentRegistryError::InvalidInput { message }) if message.contains("does not exist in vault")
    ));
    // The other universe holds a credential of that id in its own vault,
    // which this universe does not have.
    let other = live_store("environment-credentials-other", 1024).await;
    retrievable_credential(&other, "cred_registry").await;
    assert!(matches!(
        store
            .put_variables(refused(EnvironmentVariableSource::Credential {
                credential_id: CredentialId::new("cred_registry"),
                vault_id: other.config().vault_id,
            }))
            .await,
        Err(EnvironmentRegistryError::InvalidInput { message }) if message.contains("not attached")
    ));
    delete_fixture_universe(&other).await;

    store
        .delete_variable(&environment_id, "REGISTRY_TOKEN")
        .await
        .expect("unbind");
    assert_eq!(
        EnvironmentVariableStore::list_variables(&store, &environment_id)
            .await
            .expect("list after unbind")
            .len(),
        1
    );
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Postgres env"]
async fn pg_live_universe_delete_removes_registered_environments_and_their_variables() {
    use environments::{
        CreateEnvironmentRegistrationKey, CreateRegisteredEnvironment,
        EnvironmentRegistrationKeyId, EnvironmentRegistrationKeyStore, EnvironmentVariableSource,
        EnvironmentVariableStore, RegisteredIdentityMode, RegistrationKeyPolicy,
        mint_registration_key,
    };

    let store = live_store("environment-universe-delete", 1024).await;
    let universe_id = store.config().universe_id;
    let minted = mint_registration_key(
        EnvironmentRegistrationKeyId::new("fleet"),
        RegistrationKeyPolicy {
            display_name: "Fleet".to_owned(),
            identity_mode: RegisteredIdentityMode::Persistent,
            max_active_environments: None,
            ephemeral_disconnect_grace_ms: None,
            offline_close_after_ms: None,
            declared_only: false,
            expires_at_ms: None,
        },
        1,
    )
    .expect("mint key");
    store
        .create_registration_key(CreateEnvironmentRegistrationKey {
            secret_hash: minted.secret.secret_hash.clone(),
            record: minted.record.clone(),
        })
        .await
        .expect("create key");
    let environment_id = EnvironmentId::new("pod-0");
    store
        .create_registered_environment(CreateRegisteredEnvironment {
            registration_key_id: minted.record.registration_key_id.clone(),
            secret_hash: minted.secret.secret_hash.clone(),
            environment_id: environment_id.clone(),
            daemon_public_key: test_daemon_public_key(),
            display_name: None,
            metadata: Default::default(),
            daemon_build: test_build("1.0.0"),
            created_at_ms: 2,
        })
        .await
        .expect("admit registered environment");
    let secret_id = SecretId::new("authsec_pod_token");
    store
        .put_secret(PutSecretRecord {
            secret_id: secret_id.clone(),
            secret_kind: SECRET_KIND_STATIC_TOKEN.to_owned(),
            value: SecretValue::new("token"),
            created_at_ms: 3,
        })
        .await
        .expect("put secret");
    let credential_id = CredentialId::new("cred_pod_token");
    store
        .create_credential(CreateCredentialRecord {
            credential_id: credential_id.clone(),
            provider_id: "static".to_owned(),
            provider_kind: CredentialProviderKind::StaticToken,
            exposure: credentials::CredentialExposure::Retrievable,
            created_by: api::Attribution::Local,
            display_name: None,
            subject_hint: None,
            scopes: Vec::new(),
            audience: None,
            access_token_secret: Some(secret_id),
            refresh_token_secret: None,
            oauth_client: None,
            expires_at_ms: None,
            status: CredentialStatus::Active,
            metadata: serde_json::json!({}),
            created_at_ms: 3,
        })
        .await
        .expect("create credential");
    store
        .put_variables(secret_variable(
            environment_id.clone(),
            "POD_TOKEN",
            EnvironmentVariableSource::Credential {
                credential_id: credential_id.clone(),
                vault_id: store.config().vault_id,
            },
            4,
        ))
        .await
        .expect("bind credential");
    let provider_id = model_api_key_provider(&store, "model:openai", None).await;
    store
        .put_variables(secret_variable(
            environment_id.clone(),
            "OPENAI_API_KEY",
            EnvironmentVariableSource::ProviderKey {
                provider_id,
                vault_id: store.config().vault_id,
            },
            4,
        ))
        .await
        .expect("bind provider key");
    // An MCP server holds the same credential as its bearer and in a header.
    let mut server = put_mcp_server("pod-tracker", McpServerStatus::Active);
    server.execution = mcp::McpExecution::Runtime;
    server.auth_policy = McpServerAuthPolicy::RequiredBearer;
    server.credential_id = Some(credential_id.clone());
    server.credential_vault_id = Some(store.config().vault_id);
    server.headers.insert(
        "x-api-key".to_owned(),
        credentials::RequestHeaderValue::Credential {
            credential_id: credential_id.clone(),
            vault_id: Some(store.config().vault_id),
        },
    );
    store
        .put_server(server, None)
        .await
        .expect("MCP server holding the credential");
    // And a binding to a credential in an attached shared vault, which the
    // universe delete leaves in place.
    let shared = shared_vault(&store, "pod-shared").await;
    store_pg::put_universe_vaults(store.pool(), universe_id, &[shared.config().vault_id])
        .await
        .expect("attach shared vault");
    let shared_credential = retrievable_credential(&shared, "cred_shared_pod").await;
    store
        .put_variables(secret_variable(
            environment_id.clone(),
            "SHARED_TOKEN",
            EnvironmentVariableSource::Credential {
                credential_id: shared_credential.clone(),
                vault_id: shared.config().vault_id,
            },
            4,
        ))
        .await
        .expect("bind shared credential");

    // Outside a universe delete the references still hold.
    assert!(matches!(
        store.delete_credential(&credential_id).await,
        Err(CredentialRegistryError::Store { .. })
    ));
    assert!(matches!(
        shared.delete_credential(&shared_credential).await,
        Err(CredentialRegistryError::Store { .. })
    ));
    assert_eq!(
        violated_constraint(
            sqlx::query(
                "DELETE FROM environment_registration_keys WHERE universe_id = $1 AND registration_key_id = 'fleet'",
            )
            .bind(universe_id)
            .execute(store.pool())
            .await
        )
        .as_deref(),
        Some("environments_registration_key_fk")
    );

    assert!(
        store_pg::delete_universe(store.pool(), universe_id)
            .await
            .expect("delete universe with registered environment and credential binding")
    );
    for table in [
        "environments",
        "environment_registration_keys",
        "environment_registration_key_secrets",
        "environment_variables",
        "mcp_servers",
        "mcp_server_headers",
        "credentials_universe_vaults",
        "credentials_vaults",
    ] {
        let remaining: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT count(*) FROM {table} WHERE universe_id = $1"
        )))
        .bind(universe_id)
        .fetch_one(store.pool())
        .await
        .expect("count remaining rows");
        assert_eq!(remaining, 0, "{table} cascades with the universe");
    }
    // The universe's own vault went with it, and its credentials with it.
    for table in [
        "credentials",
        "credentials_secrets",
        "credentials_providers",
    ] {
        let remaining: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT count(*) FROM {table} WHERE vault_id = $1"
        )))
        .bind(universe_id)
        .fetch_one(store.pool())
        .await
        .expect("count remaining rows");
        assert_eq!(remaining, 0, "{table} cascades with the own vault");
    }
    // The shared vault and its credential stay, and nothing holds the
    // credential any more.
    let kept = store_pg::read_vault(store.pool(), shared.config().vault_id)
        .await
        .expect("read shared vault")
        .expect("the shared vault outlives the universe");
    assert_eq!(kept.universes, 0);
    shared
        .delete_credential(&shared_credential)
        .await
        .expect("the shared credential is free once its user is gone");
    assert!(
        store_pg::delete_vault(store.pool(), shared.config().vault_id)
            .await
            .expect("delete shared vault")
    );
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Postgres + MinIO env"]
async fn pg_live_session_metadata_filters_by_containment_and_put_replaces() {
    use harness::storage::{ListSessions, SessionListPage};
    use std::collections::BTreeMap;

    let store = live_store("session-metadata", 64).await;
    let pair = |key: &str, value: &str| (key.to_owned(), value.to_owned());
    let harbor = BTreeMap::from([
        pair("source", "harbor"),
        pair("job", "nightly"),
        pair("trial", "1"),
    ]);
    for (name, metadata, created_at_ms) in [
        ("meta-harbor", harbor.clone(), 10),
        (
            "meta-bot",
            BTreeMap::from([pair("source", "bot"), pair("bot", "triage")]),
            20,
        ),
        ("meta-none", BTreeMap::new(), 30),
    ] {
        store
            .create_session(CreateSession {
                session_id: SessionId::new(name),
                display_name: None,
                display_name_source: None,
                metadata,
                origin: None,
                delete_after_close_ms: None,
                created_at_ms,
            })
            .await
            .expect("create session");
    }
    let list = |metadata: BTreeMap<String, String>| ListSessions {
        limit: 10,
        metadata,
        ..Default::default()
    };
    let ids = |page: SessionListPage| {
        page.sessions
            .into_iter()
            .map(|record| record.session_id.as_str().to_owned())
            .collect::<Vec<_>>()
    };

    // The stored map comes back verbatim through load and list.
    let loaded = store
        .load_session(&SessionId::new("meta-harbor"))
        .await
        .expect("load")
        .expect("exists");
    assert_eq!(loaded.metadata, harbor);

    // One pair, two pairs (AND), a mismatched value, a missing key, no filter.
    for (filter, expected) in [
        (
            BTreeMap::from([pair("source", "harbor")]),
            vec!["meta-harbor"],
        ),
        (
            BTreeMap::from([pair("source", "harbor"), pair("job", "nightly")]),
            vec!["meta-harbor"],
        ),
        (
            BTreeMap::from([pair("source", "harbor"), pair("job", "weekly")]),
            vec![],
        ),
        (BTreeMap::from([pair("job", "")]), vec!["meta-harbor"]),
        (
            BTreeMap::from([pair("source", "")]),
            vec!["meta-bot", "meta-harbor"],
        ),
        (BTreeMap::from([pair("task", "")]), vec![]),
        (BTreeMap::from([pair("task", "x")]), vec![]),
        (
            BTreeMap::new(),
            vec!["meta-none", "meta-bot", "meta-harbor"],
        ),
    ] {
        let page = store
            .list_sessions(list(filter.clone()))
            .await
            .expect("list");
        assert_eq!(ids(page), expected, "filter {filter:?}");
    }

    // Put replaces the whole map and leaves updated_at_ms alone.
    let replaced = store
        .set_session_metadata(
            &SessionId::new("meta-harbor"),
            BTreeMap::from([pair("owner", "lukas")]),
        )
        .await
        .expect("set metadata");
    assert_eq!(replaced.metadata, BTreeMap::from([pair("owner", "lukas")]));
    assert_eq!(replaced.updated_at_ms, 10);
    assert!(
        ids(store
            .list_sessions(list(BTreeMap::from([pair("job", "nightly")])))
            .await
            .expect("list after put"))
        .is_empty()
    );
    assert_eq!(
        ids(store
            .list_sessions(list(BTreeMap::from([pair("owner", "lukas")])))
            .await
            .expect("list by new key")),
        vec!["meta-harbor"]
    );
    let cleared = store
        .set_session_metadata(&SessionId::new("meta-harbor"), BTreeMap::new())
        .await
        .expect("clear metadata");
    assert!(cleared.metadata.is_empty());
    assert!(matches!(
        store
            .set_session_metadata(&SessionId::new("meta-missing"), BTreeMap::new())
            .await,
        Err(SessionStoreError::SessionNotFound { .. })
    ));
}

async fn live_store(test_name: &str, inline_threshold_bytes: usize) -> PgStore {
    let database_url = env_or_dotenv_var("LIGHTSPEED_TEST_POSTGRES_URL").expect(
        "LIGHTSPEED_TEST_POSTGRES_URL must be set in env or root .env to run store-pg live tests; run ./dev.sh infra and source scripts/dev/env.sh",
    );
    let pool = PgPoolOptions::new()
        .max_connections(2)
        .connect(&database_url)
        .await
        .expect("connect to live Postgres");
    migrate_once(&pool).await;

    let prefix = env_or_dotenv_var("LIGHTSPEED_OBJECT_STORE_PREFIX")
        .unwrap_or_else(|_| "lightspeed".to_string());
    let config = PgStoreConfig::new(Uuid::new_v4())
        .with_inline_threshold_bytes(inline_threshold_bytes)
        .with_object_prefix(format!("{}/tests/{}", prefix.trim_matches('/'), test_name))
        .with_secrets_master_key(random_master_key());
    let store = PgStore::with_object_store(pool, live_object_store(), config);
    store.ensure_universe().await.expect("ensure test universe");
    store
}

async fn delete_fixture_universe(store: &PgStore) {
    store_pg::delete_universe(store.pool(), store.config().universe_id)
        .await
        .expect("delete test universe");
}

fn random_master_key() -> SecretsMasterKey {
    let mut bytes = [0u8; 32];
    rand::TryRng::try_fill_bytes(&mut rand::rngs::SysRng, &mut bytes)
        .expect("OS random source unavailable");
    SecretsMasterKey::from_bytes(bytes)
}

async fn migrate_once(pool: &PgPool) {
    MIGRATED
        .get_or_try_init(|| async {
            PgStore::migrate(pool)
                .await
                .map_err(|error| format!("apply store-pg migration: {error}"))
        })
        .await
        .expect("apply store-pg migration");
}

fn live_object_store() -> Arc<dyn ObjectStore> {
    let endpoint = env_or_dotenv_var("LIGHTSPEED_OBJECT_STORE_ENDPOINT")
        .unwrap_or_else(|_| "http://localhost:29000".to_string());
    let bucket = env_or_dotenv_var("LIGHTSPEED_OBJECT_STORE_BUCKET")
        .unwrap_or_else(|_| "lightspeed-dev".to_string());
    let region = env_or_dotenv_var("LIGHTSPEED_OBJECT_STORE_REGION")
        .unwrap_or_else(|_| "us-east-1".to_string());
    let access_key =
        env_or_dotenv_var("AWS_ACCESS_KEY_ID").unwrap_or_else(|_| "minioadmin".to_string());
    let secret_key =
        env_or_dotenv_var("AWS_SECRET_ACCESS_KEY").unwrap_or_else(|_| "minioadmin".to_string());
    let force_path_style = env_or_dotenv_var("LIGHTSPEED_OBJECT_STORE_FORCE_PATH_STYLE")
        .unwrap_or_else(|_| "true".to_string())
        .parse::<bool>()
        .expect("LIGHTSPEED_OBJECT_STORE_FORCE_PATH_STYLE must be true or false");

    let store = AmazonS3Builder::new()
        .with_bucket_name(bucket)
        .with_region(region)
        .with_endpoint(endpoint.clone())
        .with_access_key_id(access_key)
        .with_secret_access_key(secret_key)
        .with_allow_http(endpoint.starts_with("http://"))
        .with_virtual_hosted_style_request(!force_path_style)
        .build()
        .expect("build MinIO/S3 object store");
    Arc::new(store)
}

/// A real event with no effect on any projection.
fn open_event(at_ms: u64) -> UncommittedStoredEvent {
    encoded_event(
        at_ms,
        CoreAgentEvent::Environment(EnvironmentEvent::ActiveEnvironmentCleared),
    )
}

fn put_mcp_server(server_id: &str, status: McpServerStatus) -> PutMcpServerRecord {
    PutMcpServerRecord {
        server_id: McpServerId::new(server_id),
        display_name: Some(format!("{server_id} MCP")),
        server_url: format!("https://{server_id}.example.com/mcp"),
        transport: RemoteMcpTransport::StreamableHttp,
        default_server_label: server_id.to_owned(),
        description: Some(format!("{server_id} remote MCP server")),
        allowed_tools: Some(vec!["lookup_customer".to_owned()]),
        execution: mcp::McpExecution::Provider,
        exposure: mcp::McpExposure::Inject,
        approval: McpApprovalPolicy::Never,
        defer_loading: Some(true),
        allow_private_network: false,
        auth_policy: McpServerAuthPolicy::None,
        credential_id: None,
        credential_vault_id: None,
        headers: credentials::RequestHeaders::new(),
        status,
        now_ms: 10,
    }
}

fn put_oauth_mcp_server(server_id: &str, status: McpServerStatus) -> PutMcpServerRecord {
    let mut record = put_mcp_server(server_id, status);
    record.auth_policy = McpServerAuthPolicy::RequiredOAuth {
        resource: format!("https://{server_id}.example.com"),
        scopes_default: Vec::new(),
        protected_resource_metadata_url: Some(format!(
            "https://{server_id}.example.com/.well-known/oauth-protected-resource"
        )),
        authorization_server: Some("https://login.example.com".to_owned()),
    };
    record
}

struct BlobLayoutRow {
    storage_kind: String,
    has_inline_bytes: bool,
    object_key: Option<String>,
}

async fn blob_layout(store: &PgStore, blob_ref: &BlobRef) -> BlobLayoutRow {
    let row = sqlx::query(
        r#"
        SELECT storage_kind, inline_bytes IS NOT NULL AS has_inline_bytes, object_key
        FROM cas_blobs
        WHERE universe_id = $1 AND digest = $2
        "#,
    )
    .bind(store.config().universe_id)
    .bind(blob_ref.as_str().trim_start_matches("sha256:"))
    .fetch_one(store.pool())
    .await
    .expect("load blob layout row");

    BlobLayoutRow {
        storage_kind: row.try_get("storage_kind").expect("storage_kind"),
        has_inline_bytes: row.try_get("has_inline_bytes").expect("has_inline_bytes"),
        object_key: row.try_get("object_key").expect("object_key"),
    }
}

fn digest(blob_ref: &BlobRef) -> &str {
    blob_ref
        .as_str()
        .strip_prefix("sha256:")
        .expect("sha256 blob ref")
}

fn env_or_dotenv_var(name: &str) -> Result<String, std::env::VarError> {
    match std::env::var(name) {
        Ok(value) => Ok(value),
        Err(env_error) => dotenv_var(name).ok_or(env_error),
    }
}

fn dotenv_var(name: &str) -> Option<String> {
    let contents = std::fs::read_to_string(root_dotenv_path()).ok()?;
    for line in contents.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (key, value) = line.split_once('=')?;
        if key.trim() == name {
            return Some(unquote_dotenv_value(value.trim()));
        }
    }
    None
}

/// The nearest `.env`, from this crate upwards.
fn root_dotenv_path() -> PathBuf {
    let crate_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    crate_dir
        .ancestors()
        .map(|directory| directory.join(".env"))
        .find(|path| path.is_file())
        .unwrap_or_else(|| crate_dir.join(".env"))
}

fn unquote_dotenv_value(value: &str) -> String {
    if value.len() >= 2 {
        let bytes = value.as_bytes();
        if (bytes[0] == b'"' && bytes[value.len() - 1] == b'"')
            || (bytes[0] == b'\'' && bytes[value.len() - 1] == b'\'')
        {
            return value[1..value.len() - 1].to_string();
        }
    }
    value.to_string()
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires Postgres + MinIO"]
async fn pg_live_delayed_object_deletion_cannot_delete_a_reupload() {
    let store = live_store("sweep-reupload", 8).await;
    let bytes = b"object reuploaded after catalog deletion".to_vec();
    let blob_ref = store.put_bytes(bytes.clone()).await.expect("initial put");
    age_all_blobs(&store, 1_000).await;
    let removed = store
        .delete_dead_blobs(std::slice::from_ref(&blob_ref), 2_000, &[])
        .await
        .expect("delete old catalog row");
    let old_key = removed[0].object_key.clone().expect("object key");
    assert_eq!(
        store.put_bytes(bytes.clone()).await.expect("reupload"),
        blob_ref
    );
    let layout = blob_layout(&store, &blob_ref).await;
    assert_ne!(layout.object_key.as_deref(), Some(old_key.as_str()));
    let cleanup = store.delete_blob_objects(&[old_key]).await;
    assert!(cleanup.failures.is_empty());
    // A separate store has no cached bytes to mask object loss.
    let cold = PgStore::with_object_store(
        store.pool().clone(),
        live_object_store(),
        store.config().clone(),
    );
    assert_eq!(
        cold.read_bytes(&blob_ref)
            .await
            .expect("cold read after cleanup"),
        bytes
    );
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires Postgres + MinIO"]
async fn pg_live_sweep_pages_advance_past_live_rows_and_wrap() {
    let store = live_store("sweep-pages", 1024).await;
    let live = put_blob(&store, "old pinned blob").await;
    let dead = put_blob(&store, "later unreachable blob").await;
    age_all_blobs(&store, 1_000).await;
    sqlx::query("UPDATE cas_blobs SET touched_at_ms = 1001 WHERE universe_id = $1 AND digest = $2")
        .bind(store.config().universe_id)
        .bind(digest(&dead))
        .execute(store.pool())
        .await
        .expect("order rows");
    let pinned = [live.clone()];
    let first = store
        .scan_sweep_candidates(2_000, &pinned, None, 1)
        .await
        .expect("first page");
    assert_eq!(first.scanned, 1);
    assert!(first.candidates.is_empty());
    let second = store
        .scan_sweep_candidates(2_000, &pinned, first.next_cursor.as_ref(), 1)
        .await
        .expect("second page");
    assert_eq!(second.scanned, 1);
    assert_eq!(second.candidates[0].blob_ref, dead);
    let end = store
        .scan_sweep_candidates(2_000, &pinned, second.next_cursor.as_ref(), 1)
        .await
        .expect("end page");
    assert_eq!(end.scanned, 0);
    assert!(end.next_cursor.is_none());
    let wrapped = store
        .scan_sweep_candidates(2_000, &[], end.next_cursor.as_ref(), 1)
        .await
        .expect("wrapped page");
    assert_eq!(
        wrapped.candidates[0].blob_ref, live,
        "released roots are revisited"
    );
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires Postgres + MinIO"]
async fn pg_live_admission_touch_refreshes_grace_and_rejects_missing_refs() {
    let store = live_store("admission-touch", 1024).await;
    let first = put_blob(&store, "first input").await;
    let second = put_blob(&store, "second input").await;
    age_all_blobs(&store, 1_000).await;
    store
        .touch_blob_refs(&[first.clone(), first.clone(), second.clone()])
        .await
        .expect("batched touch");
    assert!(
        store
            .delete_dead_blobs(&[first, second], 2_000, &[])
            .await
            .expect("sweep")
            .is_empty()
    );
    let missing = BlobRef::from_bytes(b"missing input");
    assert!(
        matches!(store.touch_blob_refs(std::slice::from_ref(&missing)).await,
        Err(harness::storage::BlobStoreError::NotFound { blob_ref }) if blob_ref == missing)
    );
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires Postgres + MinIO"]
async fn pg_live_retain_blobs_returns_lengths_in_order_and_refreshes_grace() {
    let store = live_store("retain-blobs", 1024).await;
    let short = put_blob(&store, "short").await;
    let longer = put_blob(&store, "a longer file").await;
    age_all_blobs(&store, 1_000).await;
    let lengths = store
        .retain_blobs(&[longer.clone(), short.clone(), longer.clone()])
        .await
        .expect("batched retain");
    assert_eq!(lengths, vec![13, 5, 13]);
    assert!(
        store
            .delete_dead_blobs(&[short.clone(), longer], 2_000, &[])
            .await
            .expect("sweep")
            .is_empty()
    );
    let missing = BlobRef::from_bytes(b"missing file");
    assert!(
        matches!(store.retain_blobs(&[short, missing.clone()]).await,
        Err(harness::storage::BlobStoreError::NotFound { blob_ref }) if blob_ref == missing)
    );
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires Postgres + MinIO"]
async fn pg_live_references_find_one_blob_of_their_universe() {
    use harness::content_refs::RefStart;

    let store = live_store("find-blobs", 1024).await;
    let other = live_store("find-blobs-other", 1024).await;
    let blob_ref = put_blob(&store, "a report").await;
    put_blob(&store, "something else").await;
    let elsewhere = put_blob(&other, "only in the other universe").await;
    let start = RefStart::of(&blob_ref);
    let found = store.blobs_starting_with(&start).await.expect("find");
    assert_eq!(found, vec![blob_ref.clone()]);
    for unknown in [&elsewhere, &BlobRef::from_bytes(b"stored nowhere")] {
        let found = store.blobs_starting_with(&RefStart::of(unknown)).await;
        assert!(found.expect("find").is_empty());
    }

    // Nobody can make such pairs by accident, so the rows are made up.
    for end in ["0", "f"] {
        sqlx::query(
            "INSERT INTO cas_blobs (universe_id, digest, byte_len, storage_kind, inline_bytes,
                 created_at_ms, touched_at_ms)
             SELECT universe_id, $3, byte_len, storage_kind, inline_bytes, created_at_ms,
                 touched_at_ms
             FROM cas_blobs WHERE universe_id = $1 AND digest = $2",
        )
        .bind(store.config().universe_id)
        .bind(digest(&blob_ref))
        .bind(format!("{}{}", start.as_str(), end.repeat(48)))
        .execute(store.pool())
        .await
        .expect("another hash that starts the same");
    }
    let found = store.blobs_starting_with(&start).await.expect("find");
    assert_eq!(found.len(), 2, "the first and the last possible hash count");
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires Postgres + MinIO"]
async fn pg_live_concurrent_deletion_rolls_back_session_attachment() {
    let store = live_store("attach-race", 1024).await;
    let blob_ref = put_blob(&store, "attachment racing a delete").await;
    let session_id = SessionId::new("attach-race");
    store
        .create_session(CreateSession {
            session_id: session_id.clone(),
            metadata: Default::default(),
            display_name: None,
            display_name_source: None,
            origin: None,
            delete_after_close_ms: None,
            created_at_ms: 1,
        })
        .await
        .expect("create session");
    let mut deleting = store.pool().begin().await.expect("begin deletion");
    sqlx::query("SELECT digest FROM cas_blobs WHERE universe_id = $1 AND digest = $2 FOR UPDATE")
        .bind(store.config().universe_id)
        .bind(digest(&blob_ref))
        .execute(&mut *deleting)
        .await
        .expect("lock blob");
    let appender = store.clone();
    let append_id = session_id.clone();
    let append_ref = blob_ref.clone();
    let append = tokio::spawn(async move {
        appender
            .append(AppendSessionEvents {
                session_id: append_id,
                expected_head: None,
                events: vec![ref_event(2, &[&append_ref])],
            })
            .await
    });
    // Wait until the real append has inserted its events and is trying to
    // acquire its blob lock. This makes the destructive interleaving explicit.
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let blocked: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE datname = current_database() AND wait_event_type = 'Lock' AND query LIKE '%WITH requested AS%')")
                .fetch_one(&mut *deleting).await.expect("inspect blocked append");
            if blocked { break; }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            sqlx::query("SELECT pg_stat_clear_snapshot()").execute(&mut *deleting).await.expect("refresh activity snapshot");
        }
    }).await.expect("append must lock the blob before committing");
    sqlx::query("DELETE FROM cas_blobs WHERE universe_id = $1 AND digest = $2")
        .bind(store.config().universe_id)
        .bind(digest(&blob_ref))
        .execute(&mut *deleting)
        .await
        .expect("delete blob");
    deleting.commit().await.expect("commit deletion");
    assert!(
        matches!(append.await.expect("append task"), Err(SessionStoreError::MissingBlobs { blob_refs, .. }) if blob_refs == vec![blob_ref])
    );
    assert!(
        store.head(&session_id).await.expect("head").is_none(),
        "no dangling event commits"
    );
    assert_eq!(session_root_count(&store, &session_id).await, 0);
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires Postgres + MinIO"]
async fn pg_live_sweep_cursor_is_stored_per_universe_and_holds_nothing() {
    let store = live_store("sweep-cursor", 1024).await;
    let other = live_store("sweep-cursor-other", 1024).await;
    assert_eq!(store.load_sweep_cursor().await.expect("load"), None);

    let digest_ref = store
        .put_bytes(b"blob the cursor names".to_vec())
        .await
        .expect("put");
    let cursor = store_pg::CasSweepCursor {
        touched_at_ms: 42,
        blob_ref: digest_ref.clone(),
    };
    store
        .save_sweep_cursor(Some(&cursor))
        .await
        .expect("insert");
    assert_eq!(store.load_sweep_cursor().await.expect("load"), Some(cursor));
    assert_eq!(
        other.load_sweep_cursor().await.expect("other universe"),
        None
    );

    let moved = store_pg::CasSweepCursor {
        touched_at_ms: 43,
        blob_ref: digest_ref.clone(),
    };
    store.save_sweep_cursor(Some(&moved)).await.expect("update");
    assert_eq!(store.load_sweep_cursor().await.expect("load"), Some(moved));

    // A cursor is a position, so the blob it names can still be collected.
    let deleted = store
        .delete_dead_blobs(std::slice::from_ref(&digest_ref), u64::MAX / 2, &[])
        .await
        .expect("the cursor is not a holder");
    assert_eq!(deleted.len(), 1);
    assert!(store.load_sweep_cursor().await.expect("load").is_some());

    store.save_sweep_cursor(None).await.expect("clear");
    assert_eq!(store.load_sweep_cursor().await.expect("load"), None);
    store.save_sweep_cursor(None).await.expect("clear again");
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires Postgres + MinIO"]
async fn pg_live_sweep_leadership_is_exclusive_and_released_on_drop() {
    let store = live_store("sweep-leader", 1024).await;
    let mut leader = store_pg::CasSweepLeader::try_acquire(store.pool())
        .await
        .expect("acquire")
        .expect("leader");
    assert!(
        store_pg::CasSweepLeader::try_acquire(store.pool())
            .await
            .expect("competing acquire")
            .is_none()
    );
    leader.check().await.expect("leader connection");
    drop(leader);
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if let Some(_next) = store_pg::CasSweepLeader::try_acquire(store.pool())
                .await
                .expect("successor acquire")
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("leadership must be released on drop");
}

async fn session_root_count(store: &PgStore, session_id: &SessionId) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM cas_session_roots WHERE universe_id = $1 AND session_id = $2",
    )
    .bind(store.config().universe_id)
    .bind(session_id.as_str())
    .fetch_one(store.pool())
    .await
    .expect("count session roots")
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires Postgres + MinIO"]
async fn pg_live_concurrent_holder_commit_blocks_a_stale_sweep() {
    let store = live_store("holder-wins", 1024).await;
    let blob_ref = put_blob(&store, "holder commits after sweep snapshot").await;
    let session_id = SessionId::new("holder-wins");
    store
        .create_session(CreateSession {
            session_id: session_id.clone(),
            metadata: Default::default(),
            display_name: None,
            display_name_source: None,
            origin: None,
            delete_after_close_ms: None,
            created_at_ms: 1,
        })
        .await
        .expect("create session");
    age_all_blobs(&store, 1_000).await;
    // Hold the same locks an append takes, then let a real sweep take its
    // snapshot before this holder commits. The FK must catch that stale read.
    let mut attaching = store.pool().begin().await.expect("attachment transaction");
    sqlx::query(
        "SELECT digest FROM cas_blobs WHERE universe_id = $1 AND digest = $2 FOR KEY SHARE",
    )
    .bind(store.config().universe_id)
    .bind(digest(&blob_ref))
    .execute(&mut *attaching)
    .await
    .expect("hold blob");
    sqlx::query(
        "INSERT INTO cas_session_roots (universe_id, session_id, digest) VALUES ($1, $2, $3)",
    )
    .bind(store.config().universe_id)
    .bind(session_id.as_str())
    .bind(digest(&blob_ref))
    .execute(&mut *attaching)
    .await
    .expect("insert holder");
    let sweeper = store.clone();
    let candidate = blob_ref.clone();
    let sweep =
        tokio::spawn(async move { sweeper.delete_dead_blobs(&[candidate], 2_000, &[]).await });
    tokio::time::timeout(std::time::Duration::from_millis(800), async {
        loop {
            let blocked: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE datname = current_database() AND wait_event_type = 'Lock' AND query LIKE '%DELETE FROM cas_blobs AS b%')")
                .fetch_one(&mut *attaching).await.expect("inspect blocked sweep");
            if blocked { break; }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            sqlx::query("SELECT pg_stat_clear_snapshot()").execute(&mut *attaching).await.expect("refresh activity snapshot");
        }
    }).await.expect("sweep must wait for attachment");
    attaching.commit().await.expect("commit holder");
    assert!(matches!(
        sweep.await.expect("sweep task"),
        Err(store_pg::CasSweepError::HolderConflict { .. })
    ));
    assert!(store.has_blob(&blob_ref).await.expect("held blob survives"));
    assert_eq!(session_root_count(&store, &session_id).await, 1);
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires Postgres + MinIO"]
async fn pg_live_concurrent_puts_leave_one_readable_object() {
    use futures_util::TryStreamExt;
    let store = live_store("concurrent-puts", 8).await;
    let bytes = b"the same concurrent object upload".to_vec();
    let expected = BlobRef::from_bytes(&bytes);
    let results =
        futures_util::future::join_all((0..16).map(|_| store.put_bytes(bytes.clone()))).await;
    for result in results {
        assert_eq!(result.expect("concurrent put"), expected);
    }
    let prefix = object_store::path::Path::from(store_pg::universe_cas_object_prefix(
        &store.config().object_prefix,
        store.config().universe_id,
    ));
    let objects = live_object_store()
        .list(Some(&prefix))
        .try_collect::<Vec<_>>()
        .await
        .expect("list uploads");
    assert_eq!(
        objects.len(),
        1,
        "losing uploads must clean up their private keys"
    );
    let cold = PgStore::with_object_store(
        store.pool().clone(),
        live_object_store(),
        store.config().clone(),
    );
    assert_eq!(cold.read_bytes(&expected).await.expect("cold read"), bytes);
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Postgres + MinIO env"]
async fn pg_live_concurrent_inline_puts_of_the_same_bytes_all_succeed() {
    // Identical tool results stored by sibling calls race to insert one
    // inline row; every writer must get the ref, none a duplicate-key error.
    let store = Arc::new(live_store("concurrent-inline-puts", 1024).await);
    for round in 0..64 {
        let bytes = format!("the same concurrent inline result {round}").into_bytes();
        let expected = BlobRef::from_bytes(&bytes);
        let writers = (0..8)
            .map(|_| {
                let store = store.clone();
                let bytes = bytes.clone();
                tokio::spawn(async move { store.put_bytes(bytes).await })
            })
            .collect::<Vec<_>>();
        for writer in writers {
            let result = writer.await.expect("writer task");
            assert_eq!(result.expect("concurrent inline put"), expected);
        }
        assert_eq!(store.read_bytes(&expected).await.expect("read"), bytes);
    }
}

// ---------------------------------------------------------------------------
// Environments
// ---------------------------------------------------------------------------

/// Register a provider with a unique id (providers are deployment-wide),
/// limited to bound universes, and bind it to the store's universe.
async fn bound_test_provider(store: &PgStore, name: &str) -> EnvironmentProviderId {
    let provider_id = EnvironmentProviderId::new(format!("{name}-{}", Uuid::new_v4().simple()));
    store
        .put_provider(PutEnvironmentProvider {
            provider_id: provider_id.clone(),
            display_name: None,
            controller_endpoint: EnvironmentEndpoint::parse("ws://127.0.0.1:9100/control")
                .expect("endpoint"),
            data_route_base: None,
            credential: ProviderCredentialChange::Keep,
            updated_at_ms: 1,
        })
        .await
        .expect("register provider");
    store
        .put_provider_binding(PutEnvironmentProviderBinding {
            universe_id: store.config().universe_id,
            provider_id: provider_id.clone(),
            updated_at_ms: 2,
        })
        .await
        .expect("bind provider");
    provider_id
}

fn create_environment(
    provider_id: &EnvironmentProviderId,
    request_id: &str,
    environment_id: &str,
    created_at_ms: i64,
) -> CreateEnvironment {
    CreateEnvironment {
        request_id: EnvironmentProvisionRequestId::new(request_id),
        environment_id: EnvironmentId::new(environment_id),
        provider_id: provider_id.clone(),
        template_id: EnvironmentTemplateId::new("rust-v1"),
        idle: None,
        display_name: None,
        metadata: Default::default(),
        variables: Default::default(),
        network: None,
        workspaces: std::collections::BTreeMap::new(),
        created_at_ms,
    }
}

/// One variable whose secret comes from `source`.
fn secret_variable(
    environment_id: EnvironmentId,
    name: &str,
    source: environments::EnvironmentVariableSource,
    at_ms: i64,
) -> environments::PutEnvironmentVariables {
    environments::PutEnvironmentVariables {
        environment_id,
        variables: [(
            name.to_owned(),
            environments::EnvironmentVariableDraft {
                source,
                delivery: environments::EnvironmentVariableDelivery::Value,
                description: None,
                metadata: Default::default(),
            },
        )]
        .into(),
        create_only: false,
        at_ms,
    }
}

fn test_build(version: &str) -> DaemonBuild {
    DaemonBuild {
        version: Some(version.to_owned()),
        git_sha: None,
        protocol_version: environment_protocol::ENVD_PROTOCOL_VERSION,
        protocol_revision: 2,
        os: Some(environments::DaemonOs::Windows),
    }
}

/// A fresh lowercase-hex daemon public key; unique deployment-wide.
fn test_daemon_public_key() -> String {
    format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple())
}

/// The constraint a refused statement violated.
fn violated_constraint<T>(result: Result<T, sqlx::Error>) -> Option<String> {
    result.err().and_then(|error| {
        error
            .as_database_error()
            .and_then(|database| database.constraint().map(str::to_owned))
    })
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Postgres + MinIO env"]
async fn pg_live_environment_provider_credentials_are_optional_and_sealed() {
    let store = live_store("environment-providers", 1024).await;
    let universe_id = store.config().universe_id;
    let provider_id = EnvironmentProviderId::new(format!("provider-{}", Uuid::new_v4().simple()));
    let endpoint = EnvironmentEndpoint::parse("ws://127.0.0.1:9100/control").expect("endpoint");
    let put = |display_name: Option<&str>,
               data_route_base: Option<DataRouteBase>,
               credential: ProviderCredentialChange,
               updated_at_ms: i64| PutEnvironmentProvider {
        provider_id: provider_id.clone(),
        display_name: display_name.map(str::to_owned),
        controller_endpoint: endpoint.clone(),
        data_route_base,
        credential,
        updated_at_ms,
    };

    // A new provider needs no credential, and its data route base derives
    // from the controller endpoint.
    let bare = store
        .put_provider(put(None, None, ProviderCredentialChange::Keep, 1))
        .await
        .expect("register provider without a credential");
    assert!(!bare.has_credential);
    assert!(
        store
            .read_provider_credential(&provider_id)
            .await
            .expect("read absent credential")
            .is_none()
    );
    assert_eq!(
        bare.effective_data_route_base()
            .expect("derived data route base")
            .as_str(),
        "ws://127.0.0.1:9100/routes"
    );

    // A set credential is sealed at rest.
    let base = DataRouteBase::new("ws://127.0.0.1:9100/data").expect("base");
    let sealed = store
        .put_provider(put(
            Some("Guard"),
            Some(base.clone()),
            ProviderCredentialChange::Set(SecretValue::new("guard-bearer-secret")),
            2,
        ))
        .await
        .expect("set credential");
    assert!(sealed.has_credential);
    assert_eq!(sealed.data_route_base, Some(base.clone()));
    assert_eq!((sealed.created_at_ms, sealed.updated_at_ms), (1, 2));
    let ciphertext: Vec<u8> = sqlx::query_scalar(
        "SELECT credential_ciphertext FROM environment_providers WHERE provider_id = $1",
    )
    .bind(provider_id.as_str())
    .fetch_one(store.pool())
    .await
    .expect("read sealed credential");
    assert!(
        !ciphertext
            .windows(b"guard-bearer-secret".len())
            .any(|window| window == b"guard-bearer-secret")
    );

    // Keep leaves the stored credential; Clear removes all three columns.
    let renamed = store
        .put_provider(put(
            Some("Renamed"),
            Some(base),
            ProviderCredentialChange::Keep,
            3,
        ))
        .await
        .expect("rename provider");
    assert!(renamed.has_credential);
    assert_eq!(
        store
            .read_provider_credential(&provider_id)
            .await
            .expect("read credential")
            .expect("credential kept")
            .expose(),
        "guard-bearer-secret"
    );
    let cleared = store
        .put_provider(put(None, None, ProviderCredentialChange::Clear, 4))
        .await
        .expect("clear credential");
    assert!(!cleared.has_credential);
    assert!(cleared.data_route_base.is_none());
    let columns: (Option<String>, Option<Vec<u8>>, Option<Vec<u8>>) = sqlx::query_as(
        "SELECT credential_key_id, credential_nonce, credential_ciphertext FROM environment_providers WHERE provider_id = $1",
    )
    .bind(provider_id.as_str())
    .fetch_one(store.pool())
    .await
    .expect("read credential columns");
    assert_eq!(columns, (None, None, None));
    assert!(
        store
            .list_providers()
            .await
            .expect("list providers")
            .contains(&cleared)
    );

    // Bindings are keyed by provider; a missing provider is NotFound.
    store
        .put_provider_binding(PutEnvironmentProviderBinding {
            universe_id,
            provider_id: provider_id.clone(),
            updated_at_ms: 5,
        })
        .await
        .expect("bind provider");
    let rebound = store
        .put_provider_binding(PutEnvironmentProviderBinding {
            universe_id,
            provider_id: provider_id.clone(),
            updated_at_ms: 6,
        })
        .await
        .expect("bind again");
    assert_eq!((rebound.created_at_ms, rebound.updated_at_ms), (5, 6));
    assert_eq!(
        store
            .read_provider_binding(universe_id, &provider_id)
            .await
            .expect("read binding"),
        rebound
    );
    assert_eq!(
        store
            .list_provider_bindings(universe_id)
            .await
            .expect("list bindings"),
        vec![rebound]
    );
    assert!(matches!(
        store
            .put_provider_binding(PutEnvironmentProviderBinding {
                universe_id,
                provider_id: EnvironmentProviderId::new(format!(
                    "missing-{}",
                    Uuid::new_v4().simple()
                )),
                updated_at_ms: 6,
            })
            .await,
        Err(EnvironmentRegistryError::NotFound {
            kind: "environment_provider",
            ..
        })
    ));

    // Removing a binding prevents new creates.
    store
        .delete_provider_binding(universe_id, &provider_id)
        .await
        .expect("unbind");
    assert!(matches!(
        store
            .create_environment(create_environment(
                &provider_id,
                "provider-request",
                "provider-env",
                10,
            ))
            .await,
        Err(EnvironmentRegistryError::InvalidInput { .. })
    ));
    store
        .put_provider_binding(PutEnvironmentProviderBinding {
            universe_id,
            provider_id: provider_id.clone(),
            updated_at_ms: 7,
        })
        .await
        .expect("bind again");
    let environment = store
        .create_environment(create_environment(
            &provider_id,
            "provider-request",
            "provider-env",
            10,
        ))
        .await
        .expect("create environment");
    assert!(matches!(
        store.delete_provider(&provider_id).await,
        Err(EnvironmentRegistryError::InvalidInput { .. })
    ));
    store
        .begin_close_environment(BeginCloseEnvironment {
            environment_id: environment.environment_id.clone(),
            reason: EnvironmentCloseReason::Requested,
            at_ms: 11,
        })
        .await
        .expect("begin close");
    let closed = store
        .finish_close_environment(FinishCloseEnvironment {
            environment_id: environment.environment_id.clone(),
            at_ms: 12,
        })
        .await
        .expect("finish close");
    assert_eq!(closed.state, EnvironmentState::Closed);
    store
        .delete_provider_binding(universe_id, &provider_id)
        .await
        .expect("delete binding once its environments are closed");
    store
        .delete_provider(&provider_id)
        .await
        .expect("closed environments do not hold a provider");

    // Re-registering the provider grants no access.
    store
        .put_provider(put(None, None, ProviderCredentialChange::Keep, 20))
        .await
        .expect("register again");
    assert!(matches!(
        store
            .create_environment(create_environment(
                &provider_id,
                "open-request",
                "open-env",
                21,
            ))
            .await,
        Err(EnvironmentRegistryError::InvalidInput { .. })
    ));

    // The all-or-none credential CHECK names its NULL case explicitly.
    let orphan_id = format!("check-{}", Uuid::new_v4().simple());
    let refused = sqlx::query(
        "INSERT INTO environment_providers (provider_id, controller_endpoint, credential_nonce, credential_ciphertext, created_at_ms, updated_at_ms) VALUES ($1, 'ws://127.0.0.1:1/control', $2, $3, 1, 1)",
    )
    .bind(&orphan_id)
    .bind(vec![0_u8; 12])
    .bind(vec![1_u8; 16])
    .execute(store.pool())
    .await;
    assert_eq!(
        violated_constraint(refused).as_deref(),
        Some("environment_providers_credential_all_or_none")
    );

    delete_fixture_universe(&store).await;
    store
        .delete_provider(&provider_id)
        .await
        .expect("delete test provider");
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Postgres + MinIO env"]
async fn pg_live_provisioned_environment_lifecycle_follows_the_domain_rules() {
    use environments::{
        EndProvisionedEnvironment, EnvironmentDisplayStatus, FailEnvironment, IdlePolicy,
        ObservedTarget, OpenEnvironment, PowerState, RecordTargetObservation,
        ScheduleEnvironmentAttempt, TargetPhase, UpdateEnvironment,
    };

    let store = live_store("environment-lifecycle", 1024).await;
    let provider_id = bound_test_provider(&store, "lifecycle").await;
    let idle = IdlePolicy {
        pause_after_ms: Some(60_000),
        ..IdlePolicy::default()
    };
    let request = CreateEnvironment {
        idle: Some(idle.clone()),
        display_name: Some("Sandbox".to_owned()),
        ..create_environment(&provider_id, "lifecycle-a", "lifecycle-a", 100)
    };

    // Creates are idempotent per request id with identical inputs.
    let created = store
        .create_environment(request.clone())
        .await
        .expect("create");
    assert_eq!(created.state, EnvironmentState::Provisioning);
    let source = created.provisioned().expect("provisioned").clone();
    assert_eq!(source.idle, Some(idle));
    assert_eq!((source.next_attempt_at_ms, source.attempts), (Some(100), 0));
    assert_eq!(
        store
            .create_environment(CreateEnvironment {
                created_at_ms: 200,
                ..request.clone()
            })
            .await
            .expect("retry create"),
        created
    );
    assert!(matches!(
        store
            .create_environment(CreateEnvironment {
                template_id: EnvironmentTemplateId::new("other-template"),
                ..request.clone()
            })
            .await,
        Err(EnvironmentRegistryError::AlreadyExists {
            kind: "environment_request",
            ..
        })
    ));
    assert_eq!(
        store
            .read_environment(&created.environment_id)
            .await
            .expect("read back"),
        created
    );
    assert!(matches!(
        store
            .create_environment(create_environment(
                &EnvironmentProviderId::new(format!("missing-{}", Uuid::new_v4().simple())),
                "lifecycle-missing",
                "lifecycle-missing",
                100,
            ))
            .await,
        Err(EnvironmentRegistryError::NotFound {
            kind: "environment_provider",
            ..
        })
    ));

    // The work queue holds due provisioning rows only.
    let due = |rows: Vec<environments::EnvironmentRecord>| {
        rows.iter()
            .any(|record| record.environment_id == created.environment_id)
    };
    assert!(!due(store
        .list_environment_work(99, 10)
        .await
        .expect("work")));
    assert!(due(store
        .list_environment_work(100, 10)
        .await
        .expect("work")));
    let scheduled = store
        .schedule_environment_attempt(ScheduleEnvironmentAttempt {
            environment_id: created.environment_id.clone(),
            expected_state: EnvironmentState::Provisioning,
            next_attempt_at_ms: 2_100,
            attempts: 1,
            state_message: Some("waiting for the provider: booting".to_owned()),
            at_ms: 101,
        })
        .await
        .expect("schedule");
    let source = scheduled.provisioned().expect("provisioned");
    assert_eq!(
        (source.next_attempt_at_ms, source.attempts),
        (Some(2_100), 1)
    );
    assert_eq!(
        scheduled.state_message.as_deref(),
        Some("waiting for the provider: booting")
    );
    assert!(!due(store
        .list_environment_work(2_099, 10)
        .await
        .expect("work")));

    // Observations record the target id and keep the freshest report.
    let target = ProviderTargetId::new("pod-a").expect("target id");
    let observe = |target_id: Option<ProviderTargetId>, phase, power, at| RecordTargetObservation {
        environment_id: created.environment_id.clone(),
        provider_target_id: target_id,
        observed: ObservedTarget {
            phase,
            power,
            message: None,
            mounts: Vec::new(),
            network: None,
            observed_at_ms: 0,
        },
        public_endpoint: Some("https://a.example.test".to_owned()),
        ingress_access: Some(environments::IngressAccess::Universe),
        observed_at_ms: at,
    };
    let observed = store
        .record_target_observation(observe(
            Some(target.clone()),
            TargetPhase::Active,
            Some(PowerState::Running),
            102,
        ))
        .await
        .expect("observe");
    let source = observed.provisioned().expect("provisioned");
    assert_eq!(source.provider_target_id, Some(target.clone()));
    assert_eq!(
        source
            .observed
            .as_ref()
            .map(|observed| observed.observed_at_ms),
        Some(102)
    );
    assert_eq!(
        source.public_endpoint.as_deref(),
        Some("https://a.example.test")
    );
    assert_eq!(
        source.ingress_access,
        Some(environments::IngressAccess::Universe)
    );
    let stale = store
        .record_target_observation(observe(None, TargetPhase::Provisioning, None, 90))
        .await
        .expect("stale observation");
    assert_eq!(stale, observed);
    assert!(matches!(
        store
            .record_target_observation(observe(
                Some(ProviderTargetId::new("pod-other").expect("target id")),
                TargetPhase::Active,
                None,
                103,
            ))
            .await,
        Err(EnvironmentRegistryError::InvalidInput { .. })
    ));
    let second = store
        .create_environment(create_environment(
            &provider_id,
            "lifecycle-b",
            "lifecycle-b",
            100,
        ))
        .await
        .expect("create second");
    assert!(matches!(
        store
            .record_target_observation(RecordTargetObservation {
                environment_id: second.environment_id.clone(),
                ..observe(Some(target.clone()), TargetPhase::Active, None, 103)
            })
            .await,
        Err(EnvironmentRegistryError::AlreadyExists {
            kind: "provider_target",
            ..
        })
    ));

    // Open clears the schedule and records the build; a second open skips.
    let opened = store
        .open_environment(OpenEnvironment {
            environment_id: created.environment_id.clone(),
            daemon_build: test_build("1.2.3"),
            at_ms: 104,
        })
        .await
        .expect("open");
    assert_eq!(opened.state, EnvironmentState::Open);
    assert_eq!(opened.state_message, None);
    assert_eq!(opened.daemon_build, Some(test_build("1.2.3")));
    let source = opened.provisioned().expect("provisioned");
    assert_eq!((source.next_attempt_at_ms, source.attempts), (None, 0));
    assert_eq!(opened.display_status(), EnvironmentDisplayStatus::Ready);
    assert!(
        store
            .list_open_provisioned_environments()
            .await
            .expect("open provisioned")
            .contains(&opened)
    );
    assert_eq!(
        store
            .open_environment(OpenEnvironment {
                environment_id: created.environment_id.clone(),
                daemon_build: test_build("9.9.9"),
                at_ms: 105,
            })
            .await
            .expect("open again"),
        opened
    );

    // Fail keeps the build; the provider ending the target closes it.
    let failed = store
        .fail_environment(FailEnvironment {
            environment_id: created.environment_id.clone(),
            message: "broken".to_owned(),
            daemon_build: None,
            at_ms: 106,
        })
        .await
        .expect("fail");
    assert_eq!(failed.state, EnvironmentState::Failed);
    assert_eq!(failed.state_message.as_deref(), Some("broken"));
    assert_eq!(failed.daemon_build, Some(test_build("1.2.3")));
    let ended = store
        .end_provisioned_environment(EndProvisionedEnvironment {
            environment_id: created.environment_id.clone(),
            at_ms: 107,
        })
        .await
        .expect("end");
    assert_eq!(ended.state, EnvironmentState::Closed);
    assert_eq!(
        ended.close_reason,
        Some(EnvironmentCloseReason::ProviderEnded)
    );
    assert_eq!(
        (ended.closed_at_ms, ended.state_message.as_deref()),
        (Some(107), None)
    );
    // A closed row keeps no public endpoint, even after a late observation.
    assert_eq!(
        ended.provisioned().expect("provisioned").public_endpoint,
        None
    );
    let late = store
        .record_target_observation(observe(None, TargetPhase::Closed, None, 108))
        .await
        .expect("late observation");
    assert_eq!(
        late.provisioned().expect("provisioned").public_endpoint,
        None
    );
    assert!(matches!(
        store
            .update_environment(UpdateEnvironment {
                environment_id: created.environment_id.clone(),
                display_name: None,
                metadata: Default::default(),
                updated_at_ms: 108,
            })
            .await,
        Err(EnvironmentRegistryError::InvalidInput { .. })
    ));

    // A close accepted while a create was in flight wins over its answer.
    let closing = store
        .begin_close_environment(BeginCloseEnvironment {
            environment_id: second.environment_id.clone(),
            reason: EnvironmentCloseReason::Requested,
            at_ms: 110,
        })
        .await
        .expect("begin close");
    assert_eq!(closing.state, EnvironmentState::Closing);
    assert_eq!(
        closing
            .provisioned()
            .and_then(|source| source.next_attempt_at_ms),
        Some(110)
    );
    assert_eq!(
        store
            .open_environment(OpenEnvironment {
                environment_id: second.environment_id.clone(),
                daemon_build: test_build("1.2.3"),
                at_ms: 111,
            })
            .await
            .expect("late open"),
        closing
    );
    assert_eq!(
        store
            .fail_environment(FailEnvironment {
                environment_id: second.environment_id.clone(),
                message: "late failure".to_owned(),
                daemon_build: None,
                at_ms: 111,
            })
            .await
            .expect("late failure"),
        closing
    );
    let finished = store
        .finish_close_environment(FinishCloseEnvironment {
            environment_id: second.environment_id.clone(),
            at_ms: 112,
        })
        .await
        .expect("finish close");
    assert_eq!(
        finished.close_reason,
        Some(EnvironmentCloseReason::Requested)
    );
    assert_eq!(finished.closed_at_ms, Some(112));

    // A lagging clock is clamped to the row's own times.
    let late = store
        .create_environment(create_environment(
            &provider_id,
            "lifecycle-c",
            "lifecycle-c",
            500,
        ))
        .await
        .expect("create third");
    let clamped = store
        .begin_close_environment(BeginCloseEnvironment {
            environment_id: late.environment_id.clone(),
            reason: EnvironmentCloseReason::Requested,
            at_ms: 10,
        })
        .await
        .expect("close with a lagging clock");
    assert_eq!(clamped.state_changed_at_ms, 500);
    assert_eq!(
        clamped
            .provisioned()
            .and_then(|source| source.next_attempt_at_ms),
        Some(500)
    );

    // Updates replace the display name and caller metadata.
    let renamed = store
        .create_environment(create_environment(
            &provider_id,
            "lifecycle-d",
            "lifecycle-d",
            600,
        ))
        .await
        .expect("create fourth");
    let updated = store
        .update_environment(UpdateEnvironment {
            environment_id: renamed.environment_id.clone(),
            display_name: Some("Renamed".to_owned()),
            metadata: [("team".to_owned(), "infra".to_owned())].into(),
            updated_at_ms: 601,
        })
        .await
        .expect("update");
    assert_eq!(updated.display_name.as_deref(), Some("Renamed"));
    assert_eq!(
        updated.metadata.get("team").map(String::as_str),
        Some("infra")
    );
    assert!(matches!(
        store
            .update_environment(UpdateEnvironment {
                environment_id: renamed.environment_id.clone(),
                display_name: None,
                metadata: [("lightspeed.reserved".to_owned(), "x".to_owned())].into(),
                updated_at_ms: 602,
            })
            .await,
        Err(EnvironmentRegistryError::InvalidInput { .. })
    ));

    // External environments are open at once and close in one step.
    let external = CreateExternalEnvironment {
        request_id: EnvironmentProvisionRequestId::new("lifecycle-external"),
        environment_id: EnvironmentId::new("lifecycle-external"),
        endpoint: EnvironmentEndpoint::parse("ws://127.0.0.1:9200/envd").expect("endpoint"),
        display_name: None,
        metadata: Default::default(),
        created_at_ms: 700,
    };
    let opened_external = store
        .create_external_environment(external.clone())
        .await
        .expect("create external");
    assert_eq!(opened_external.state, EnvironmentState::Open);
    assert_eq!(
        store
            .create_external_environment(external.clone())
            .await
            .expect("retry external"),
        opened_external
    );
    assert!(matches!(
        store
            .fail_environment(FailEnvironment {
                environment_id: external.environment_id.clone(),
                message: "external".to_owned(),
                daemon_build: None,
                at_ms: 701,
            })
            .await,
        Err(EnvironmentRegistryError::InvalidInput { .. })
    ));
    let closed_external = store
        .begin_close_environment(BeginCloseEnvironment {
            environment_id: external.environment_id.clone(),
            reason: EnvironmentCloseReason::Requested,
            at_ms: 702,
        })
        .await
        .expect("close external");
    assert_eq!(closed_external.state, EnvironmentState::Closed);
    assert_eq!(closed_external.closed_at_ms, Some(702));

    // Leave nothing for a running dev reconciler to chase.
    store_pg::delete_universe(store.pool(), store.config().universe_id)
        .await
        .expect("delete test universe");
    store
        .delete_provider(&provider_id)
        .await
        .expect("delete test provider");
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Postgres + MinIO env"]
async fn pg_live_environment_listing_pages_filters_and_skips_bad_rows() {
    let store = live_store("environment-listing", 1024).await;
    let provider_id = bound_test_provider(&store, "listing").await;
    for index in 1..=5 {
        let team = if index % 2 == 1 { "a" } else { "b" };
        store
            .create_environment(CreateEnvironment {
                metadata: [("team".to_owned(), team.to_owned())].into(),
                ..create_environment(
                    &provider_id,
                    &format!("list-request-{index}"),
                    &format!("list-{index}"),
                    10,
                )
            })
            .await
            .expect("create listed environment");
    }
    store
        .begin_close_environment(BeginCloseEnvironment {
            environment_id: EnvironmentId::new("list-2"),
            reason: EnvironmentCloseReason::Requested,
            at_ms: 11,
        })
        .await
        .expect("begin close");
    store
        .finish_close_environment(FinishCloseEnvironment {
            environment_id: EnvironmentId::new("list-2"),
            at_ms: 12,
        })
        .await
        .expect("finish close");
    let ids = |page: &environments::EnvironmentPage| {
        page.environments
            .iter()
            .map(|record| record.environment_id.as_str().to_owned())
            .collect::<Vec<_>>()
    };

    // Closed rows are hidden by default; pages continue after an id.
    let first = store
        .list_environments(ListEnvironments {
            limit: 2,
            ..ListEnvironments::default()
        })
        .await
        .expect("first page");
    assert_eq!(ids(&first), ["list-1", "list-3"]);
    assert_eq!(first.next_after, Some(EnvironmentId::new("list-3")));
    let second = store
        .list_environments(ListEnvironments {
            limit: 2,
            after: first.next_after.clone(),
            ..ListEnvironments::default()
        })
        .await
        .expect("second page");
    assert_eq!(ids(&second), ["list-4", "list-5"]);
    assert_eq!(second.next_after, None);
    let all = store
        .list_environments(ListEnvironments {
            include_closed: true,
            ..ListEnvironments::default()
        })
        .await
        .expect("include closed");
    assert_eq!(all.environments.len(), 5);
    let closed = store
        .list_environments(ListEnvironments {
            state: Some(EnvironmentState::Closed),
            ..ListEnvironments::default()
        })
        .await
        .expect("closed only");
    assert_eq!(ids(&closed), ["list-2"]);
    let team_a = store
        .list_environments(ListEnvironments {
            metadata: [("team".to_owned(), "a".to_owned())].into(),
            ..ListEnvironments::default()
        })
        .await
        .expect("by metadata");
    assert_eq!(ids(&team_a), ["list-1", "list-3", "list-5"]);
    let by_provider = store
        .list_environments(ListEnvironments {
            provider_id: Some(provider_id.clone()),
            ..ListEnvironments::default()
        })
        .await
        .expect("by provider");
    assert_eq!(ids(&by_provider), ["list-1", "list-3", "list-4", "list-5"]);
    let other_provider = store
        .list_environments(ListEnvironments {
            provider_id: Some(EnvironmentProviderId::new("listing-other")),
            ..ListEnvironments::default()
        })
        .await
        .expect("by another provider");
    assert!(other_provider.environments.is_empty());
    for limit in [0, 501] {
        assert!(matches!(
            store
                .list_environments(ListEnvironments {
                    limit,
                    ..ListEnvironments::default()
                })
                .await,
            Err(EnvironmentRegistryError::InvalidInput { .. })
        ));
    }

    // A row that no longer decodes is skipped by listings instead of
    // failing them.
    let oversized: serde_json::Map<String, serde_json::Value> = (0..40)
        .map(|index| (format!("key{index}"), serde_json::json!("v")))
        .collect();
    sqlx::query(
        "UPDATE environments SET metadata_json = $3 WHERE universe_id = $1 AND environment_id = $2",
    )
    .bind(store.config().universe_id)
    .bind("list-4")
    .bind(serde_json::Value::Object(oversized))
    .execute(store.pool())
    .await
    .expect("poison row");
    let listed = store
        .list_environments(ListEnvironments::default())
        .await
        .expect("list despite a bad row");
    assert_eq!(ids(&listed), ["list-1", "list-3", "list-5"]);

    store_pg::delete_universe(store.pool(), store.config().universe_id)
        .await
        .expect("delete test universe");
    store
        .delete_provider(&provider_id)
        .await
        .expect("delete test provider");
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Postgres + MinIO env"]
async fn pg_live_environment_checks_refuse_null_positive_disjuncts() {
    use environments::{
        CreateEnvironmentRegistrationKey, EnvironmentRegistrationKeyId,
        EnvironmentRegistrationKeyStore, RegisteredIdentityMode, RegistrationKeyPolicy,
        mint_registration_key,
    };

    let store = live_store("environment-checks", 1024).await;
    let universe_id = store.config().universe_id;
    let minted = mint_registration_key(
        EnvironmentRegistrationKeyId::new("checks"),
        RegistrationKeyPolicy {
            display_name: "Checks".to_owned(),
            identity_mode: RegisteredIdentityMode::Persistent,
            max_active_environments: None,
            ephemeral_disconnect_grace_ms: None,
            offline_close_after_ms: None,
            declared_only: false,
            expires_at_ms: None,
        },
        1,
    )
    .expect("mint key");
    store
        .create_registration_key(CreateEnvironmentRegistrationKey {
            secret_hash: minted.secret.secret_hash.clone(),
            record: minted.record.clone(),
        })
        .await
        .expect("create key");

    let external = sqlx::query(
        "INSERT INTO environments (universe_id, environment_id, source_kind, state, state_changed_at_ms, request_id, created_at_ms, updated_at_ms) VALUES ($1, 'check-external', 'external', 'open', 1, 'check-external', 1, 1)",
    )
    .bind(universe_id)
    .execute(store.pool())
    .await;
    assert_eq!(
        violated_constraint(external).as_deref(),
        Some("environments_source_fields")
    );

    let public_key = test_daemon_public_key();
    for (missing, daemon_public_key, connection_changed_at_ms, last_seen_at_ms) in [
        ("daemon_public_key", None, Some(1_i64), Some(1_i64)),
        (
            "connection_changed_at_ms",
            Some(public_key.as_str()),
            None,
            Some(1),
        ),
        ("last_seen_at_ms", Some(public_key.as_str()), Some(1), None),
    ] {
        let registered = sqlx::query(
            "INSERT INTO environments (universe_id, environment_id, source_kind, state, state_changed_at_ms, registration_key_id, daemon_public_key, connected, connection_changed_at_ms, last_seen_at_ms, created_at_ms, updated_at_ms) VALUES ($1, $2, 'registered', 'open', 1, 'checks', $3, true, $4, $5, 1, 1)",
        )
        .bind(universe_id)
        .bind(format!("check-registered-{missing}").replace('_', "-"))
        .bind(daemon_public_key)
        .bind(connection_changed_at_ms)
        .bind(last_seen_at_ms)
        .execute(store.pool())
        .await;
        assert_eq!(
            violated_constraint(registered).as_deref(),
            Some("environments_source_fields"),
            "a registered row without {missing} must be refused"
        );
    }

    let observed = sqlx::query(
        "INSERT INTO environments (universe_id, environment_id, source_kind, state, state_changed_at_ms, request_id, provider_id, template_id, next_attempt_at_ms, observed_power, created_at_ms, updated_at_ms) VALUES ($1, 'check-observed', 'provisioned', 'provisioning', 1, 'check-observed', 'check-provider', 'rust-v1', 1, 'running', 1, 1)",
    )
    .bind(universe_id)
    .execute(store.pool())
    .await;
    assert_eq!(
        violated_constraint(observed).as_deref(),
        Some("environments_observation")
    );
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Postgres + MinIO env"]
async fn pg_live_registered_environments_track_connections_and_sweep() {
    use environments::{
        CreateEnvironmentRegistrationKey, CreateRegisteredEnvironment,
        EnvironmentRegistrationKeyId, EnvironmentRegistrationKeyStore, EnvironmentUse,
        EnvironmentWaitReason, MarkRegisteredConnected, MarkRegisteredDisconnected,
        REGISTERED_RECONNECT_WAIT_MS, RegisteredIdentityMode, RegistrationKeyPolicy,
        StampRegisteredSeen, mint_registration_key,
    };

    let store = live_store("environment-registered", 1024).await;
    let universe_id = store.config().universe_id;
    let create_key = |id: &str, identity_mode, grace, offline_close| {
        mint_registration_key(
            EnvironmentRegistrationKeyId::new(id),
            RegistrationKeyPolicy {
                display_name: id.to_owned(),
                identity_mode,
                max_active_environments: Some(2),
                ephemeral_disconnect_grace_ms: grace,
                offline_close_after_ms: offline_close,
                declared_only: false,
                expires_at_ms: None,
            },
            1,
        )
        .expect("mint key")
    };
    let mut secrets = std::collections::BTreeMap::new();
    for minted in [
        create_key(
            "fleet",
            RegisteredIdentityMode::Persistent,
            None,
            Some(3_600_000),
        ),
        create_key(
            "sandboxes",
            RegisteredIdentityMode::Ephemeral,
            Some(60_000),
            None,
        ),
    ] {
        store
            .create_registration_key(CreateEnvironmentRegistrationKey {
                secret_hash: minted.secret.secret_hash.clone(),
                record: minted.record.clone(),
            })
            .await
            .expect("create key");
        secrets.insert(
            minted.record.registration_key_id.to_string(),
            minted.secret.secret_hash,
        );
    }
    let admit =
        |key: &str, environment_id: &str, public_key: &str, at: i64| CreateRegisteredEnvironment {
            registration_key_id: EnvironmentRegistrationKeyId::new(key),
            secret_hash: secrets[key].clone(),
            environment_id: EnvironmentId::new(environment_id),
            daemon_public_key: public_key.to_owned(),
            display_name: Some(environment_id.to_owned()),
            metadata: Default::default(),
            daemon_build: test_build("1.0.0"),
            created_at_ms: at,
        };

    // Admission inserts an open, connected row; a known identity converges.
    let key_0 = test_daemon_public_key();
    let pod_0 = store
        .create_registered_environment(admit("fleet", "pod-0", &key_0, 100))
        .await
        .expect("admit pod-0");
    assert_eq!(pod_0.state, EnvironmentState::Open);
    assert_eq!(pod_0.request_id, None);
    let source = pod_0.registered().expect("registered").clone();
    assert!(source.connected);
    assert_eq!(source.identity_mode, RegisteredIdentityMode::Persistent);
    assert_eq!(
        (source.connection_changed_at_ms, source.last_seen_at_ms),
        (100, 100)
    );
    assert_eq!(
        store
            .create_registered_environment(admit("fleet", "pod-0-retry", &key_0, 200))
            .await
            .expect("retry admission"),
        pod_0
    );
    assert_eq!(
        store
            .read_environment_by_daemon_public_key(&key_0)
            .await
            .expect("read by daemon key"),
        Some(pod_0.clone())
    );
    assert_eq!(
        store_pg::find_registered_environment_universe(store.pool(), &key_0)
            .await
            .expect("find universe by daemon key"),
        Some(universe_id)
    );
    store
        .create_registered_environment(admit("fleet", "pod-1", &test_daemon_public_key(), 150))
        .await
        .expect("admit pod-1");
    assert!(matches!(
        store
            .create_registered_environment(admit("fleet", "pod-2", &test_daemon_public_key(), 160,))
            .await,
        Err(EnvironmentRegistryError::RegistrationCapacityExhausted { limit: 2, .. })
    ));
    let listed_universes = store_pg::list_universes_with_registered_environments(store.pool())
        .await
        .expect("universes with registered environments");
    assert!(listed_universes.contains(&universe_id));

    // The liveness stamp is coarse and conditional.
    let stamp = |at_ms| StampRegisteredSeen {
        environment_id: EnvironmentId::new("pod-0"),
        at_ms,
    };
    assert!(
        !store
            .stamp_registered_seen(stamp(300_099))
            .await
            .expect("early stamp")
    );
    assert!(
        store
            .stamp_registered_seen(stamp(300_100))
            .await
            .expect("due stamp")
    );
    assert_eq!(
        store
            .read_environment(&EnvironmentId::new("pod-0"))
            .await
            .expect("read stamped")
            .registered()
            .map(|source| source.last_seen_at_ms),
        Some(300_100)
    );
    assert!(matches!(
        store
            .stamp_registered_seen(StampRegisteredSeen {
                environment_id: EnvironmentId::new("missing"),
                at_ms: 1,
            })
            .await,
        Err(EnvironmentRegistryError::NotFound { .. })
    ));

    // Disconnects and reconnects are written on the transition only.
    let disconnected = store
        .mark_registered_disconnected(MarkRegisteredDisconnected {
            environment_id: EnvironmentId::new("pod-0"),
            at_ms: 400_000,
        })
        .await
        .expect("disconnect");
    let source = disconnected.registered().expect("registered");
    assert!(!source.connected);
    assert_eq!(source.connection_changed_at_ms, 400_000);
    assert_eq!(
        store
            .mark_registered_disconnected(MarkRegisteredDisconnected {
                environment_id: EnvironmentId::new("pod-0"),
                at_ms: 400_500,
            })
            .await
            .expect("disconnect again"),
        disconnected
    );
    assert_eq!(
        disconnected.use_gate(400_001),
        EnvironmentUse::Wait {
            reason: EnvironmentWaitReason::Disconnected,
            retry_after_ms: environments::WAIT_RETRY_AFTER_MS,
            until_ms: Some(400_000 + REGISTERED_RECONNECT_WAIT_MS),
        }
    );
    assert!(
        !store
            .stamp_registered_seen(stamp(900_000))
            .await
            .expect("stamp while away")
    );
    let reconnected = store
        .mark_registered_connected(MarkRegisteredConnected {
            environment_id: EnvironmentId::new("pod-0"),
            daemon_build: test_build("1.1.0"),
            at_ms: 410_000,
        })
        .await
        .expect("reconnect");
    let source = reconnected.registered().expect("registered");
    assert!(source.connected);
    assert_eq!(
        (source.connection_changed_at_ms, source.last_seen_at_ms),
        (410_000, 410_000)
    );
    assert_eq!(reconnected.daemon_build, Some(test_build("1.1.0")));

    // A gateway restart disconnects every connected row as of now.
    assert_eq!(
        store
            .repair_registered_connections(500_000)
            .await
            .expect("repair"),
        2
    );
    let repaired = store
        .read_environment(&EnvironmentId::new("pod-0"))
        .await
        .expect("read repaired");
    let source = repaired.registered().expect("registered");
    assert!(!source.connected);
    assert_eq!(
        (source.connection_changed_at_ms, source.last_seen_at_ms),
        (500_000, 410_000)
    );

    // Sweep rule 2: an ephemeral daemon away past its grace closes.
    store
        .create_registered_environment(admit(
            "sandboxes",
            "sbx-0",
            &test_daemon_public_key(),
            1_000_000,
        ))
        .await
        .expect("admit sbx-0");
    store
        .create_registered_environment(admit(
            "sandboxes",
            "sbx-1",
            &test_daemon_public_key(),
            1_000_000,
        ))
        .await
        .expect("admit sbx-1");
    store
        .mark_registered_disconnected(MarkRegisteredDisconnected {
            environment_id: EnvironmentId::new("sbx-0"),
            at_ms: 1_000_000,
        })
        .await
        .expect("disconnect sbx-0");
    let sweep = store
        .sweep_registered_environments(1_060_001)
        .await
        .expect("first sweep");
    assert!(sweep.disconnected.is_empty());
    assert_eq!(
        sweep.closed,
        vec![(
            EnvironmentId::new("sbx-0"),
            EnvironmentCloseReason::EphemeralGrace
        )]
    );

    // Rule 1 flips a stale connected row, which rule 2 then closes; rule 3
    // closes persistent rows away past the key's offline close-after.
    let sweep = store
        .sweep_registered_environments(4_200_000)
        .await
        .expect("second sweep");
    assert_eq!(sweep.disconnected, vec![EnvironmentId::new("sbx-1")]);
    assert_eq!(
        sweep.closed,
        vec![
            (
                EnvironmentId::new("pod-0"),
                EnvironmentCloseReason::OfflineTimeout
            ),
            (
                EnvironmentId::new("pod-1"),
                EnvironmentCloseReason::OfflineTimeout
            ),
            (
                EnvironmentId::new("sbx-1"),
                EnvironmentCloseReason::EphemeralGrace
            ),
        ]
    );
    let closed = store
        .read_environment(&EnvironmentId::new("pod-0"))
        .await
        .expect("read swept");
    assert_eq!(closed.state, EnvironmentState::Closed);
    assert_eq!(closed.closed_at_ms, Some(4_200_000));
    assert!(
        store
            .sweep_registered_environments(4_200_000)
            .await
            .expect("idle sweep")
            .closed
            .is_empty()
    );

    // A closed identity is spent.
    assert!(matches!(
        store
            .mark_registered_connected(MarkRegisteredConnected {
                environment_id: EnvironmentId::new("pod-0"),
                daemon_build: test_build("1.1.0"),
                at_ms: 4_300_000,
            })
            .await,
        Err(EnvironmentRegistryError::InvalidInput { .. })
    ));
    assert_eq!(
        store
            .create_registered_environment(admit("fleet", "pod-0-again", &key_0, 4_300_000))
            .await
            .expect("spent identity converges"),
        closed
    );
    let usage = store
        .registration_key_usage(&EnvironmentRegistrationKeyId::new("fleet"))
        .await
        .expect("usage");
    assert_eq!((usage.registered, usage.active), (2, 0));
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Postgres + MinIO env"]
async fn pg_live_declared_environments_wait_bind_release_and_keep_names_unique() {
    use environments::{
        BindRegisteredEnvironment, CreateEnvironmentRegistrationKey, CreateRegisteredEnvironment,
        DeclareRegisteredEnvironment, DeclaredOutcome, EnvironmentRegistrationKeyId,
        EnvironmentRegistrationKeyStore, MarkRegisteredConnected, MarkRegisteredDisconnected,
        RegisteredIdentityMode, RegistrationKeyPolicy, ReleaseRegisteredEnvironment,
        mint_registration_key,
    };

    let store = live_store("environment-declared", 1024).await;
    let universe_id = store.config().universe_id;
    let mint = |id: &str, identity_mode, max_active, declared_only| {
        mint_registration_key(
            EnvironmentRegistrationKeyId::new(id),
            RegistrationKeyPolicy {
                display_name: id.to_owned(),
                identity_mode,
                max_active_environments: max_active,
                ephemeral_disconnect_grace_ms: None,
                offline_close_after_ms: (identity_mode == RegisteredIdentityMode::Persistent)
                    .then_some(600_000),
                declared_only,
                expires_at_ms: None,
            },
            1,
        )
    };
    // The setting is a persistent key's only, in the domain and in the
    // schema.
    assert!(
        mint(
            "scratch-only",
            RegisteredIdentityMode::Ephemeral,
            None,
            true
        )
        .is_err()
    );
    let mut secrets = std::collections::BTreeMap::new();
    for minted in [
        mint("runners", RegisteredIdentityMode::Persistent, Some(3), true).expect("mint runners"),
        mint("scratch", RegisteredIdentityMode::Ephemeral, None, false).expect("mint scratch"),
    ] {
        let created = store
            .create_registration_key(CreateEnvironmentRegistrationKey {
                secret_hash: minted.secret.secret_hash.clone(),
                record: minted.record.clone(),
            })
            .await
            .expect("create key");
        assert_eq!(created.declared_only, minted.record.declared_only);
        secrets.insert(
            minted.record.registration_key_id.to_string(),
            minted.secret.secret_hash,
        );
    }
    assert!(
        store
            .read_registration_key(&EnvironmentRegistrationKeyId::new("runners"))
            .await
            .expect("read key")
            .declared_only
    );
    let ephemeral_declared_only = sqlx::query(
        "UPDATE environment_registration_keys SET declared_only = true WHERE universe_id = $1 AND registration_key_id = 'scratch'",
    )
    .bind(universe_id)
    .execute(store.pool())
    .await;
    assert_eq!(
        violated_constraint(ephemeral_declared_only).as_deref(),
        Some("environment_registration_keys_declared_only_persistent")
    );

    let declare =
        |key: &str, environment_id: &str, name: &str, at: i64| DeclareRegisteredEnvironment {
            environment_id: EnvironmentId::new(environment_id),
            registration_key_id: EnvironmentRegistrationKeyId::new(key),
            name: name.to_owned(),
            display_name: None,
            metadata: Default::default(),
            declared_at_ms: at,
        };
    let bind = |environment_id: &str, public_key: &str, at: i64| BindRegisteredEnvironment {
        environment_id: EnvironmentId::new(environment_id),
        registration_key_id: EnvironmentRegistrationKeyId::new("runners"),
        secret_hash: secrets["runners"].clone(),
        daemon_public_key: public_key.to_owned(),
        daemon_build: test_build("1.0.0"),
        bound_at_ms: at,
    };
    let already_exists = |result: Result<_, EnvironmentRegistryError>| match result {
        Err(EnvironmentRegistryError::AlreadyExists { kind, .. }) => kind,
        other => panic!("expected AlreadyExists, got {:?}", other.map(|_: ()| ())),
    };
    let runners = EnvironmentRegistrationKeyId::new("runners");
    let build_box = EnvironmentId::new("build-box");

    // Declared: open, with its name and no daemon, and readable by name.
    let (declared, outcome) = store
        .declare_registered_environment(declare("runners", "build-box", "runner-0", 100))
        .await
        .expect("declare");
    assert_eq!(outcome, DeclaredOutcome::Created);
    assert_eq!(declared.state, EnvironmentState::Open);
    assert_eq!(declared.request_id, None);
    assert_eq!(declared.daemon_build, None);
    let source = declared.registered().expect("registered");
    assert!(source.awaits_daemon() && !source.connected);
    assert_eq!(source.registration_name.as_deref(), Some("runner-0"));
    assert_eq!(source.identity_mode, RegisteredIdentityMode::Persistent);
    assert_eq!(
        store
            .read_environment(&build_box)
            .await
            .expect("read declared"),
        declared
    );
    assert_eq!(
        store
            .read_declared_environment(&runners, "runner-0")
            .await
            .expect("read by name"),
        Some(declared.clone())
    );
    assert_eq!(
        store
            .read_declared_environment(&runners, "runner-9")
            .await
            .expect("read unknown name"),
        None
    );

    // Declaring again converges; the key and the name are fixed.
    let (_, outcome) = store
        .declare_registered_environment(declare("runners", "build-box", "runner-0", 110))
        .await
        .expect("redeclare");
    assert_eq!(outcome, DeclaredOutcome::Unchanged);
    let (renamed, outcome) = store
        .declare_registered_environment(DeclareRegisteredEnvironment {
            display_name: Some("Build box".to_owned()),
            metadata: [("team".to_owned(), "build".to_owned())].into(),
            ..declare("runners", "build-box", "runner-0", 120)
        })
        .await
        .expect("converge");
    assert_eq!(outcome, DeclaredOutcome::Updated);
    assert_eq!(renamed.display_name.as_deref(), Some("Build box"));
    assert_eq!(
        renamed.metadata.get("team").map(String::as_str),
        Some("build")
    );
    assert_eq!(
        already_exists(
            store
                .declare_registered_environment(declare("runners", "build-box", "runner-1", 130))
                .await
                .map(|_| ())
        ),
        "environment"
    );
    assert_eq!(
        already_exists(
            store
                .declare_registered_environment(declare("runners", "other-box", "runner-0", 130))
                .await
                .map(|_| ())
        ),
        "registration_name"
    );
    assert!(matches!(
        store
            .declare_registered_environment(declare("scratch", "scratch-box", "runner-0", 130))
            .await,
        Err(EnvironmentRegistryError::InvalidInput { .. })
    ));
    assert!(matches!(
        store
            .declare_registered_environment(declare("missing-key", "lost-box", "runner-0", 130))
            .await,
        Err(EnvironmentRegistryError::NotFound { .. })
    ));

    // The schema itself refuses a registered row with neither a daemon nor
    // a name, a connected row without a daemon, and a second open row of
    // the key under one name.
    for (case, name, connected) in [
        ("nameless", None, false),
        ("connected", Some("runner-5"), true),
        ("duplicate", Some("runner-0"), false),
    ] {
        let inserted = sqlx::query(
            "INSERT INTO environments (universe_id, environment_id, source_kind, state, state_changed_at_ms, registration_key_id, registration_name, connected, connection_changed_at_ms, last_seen_at_ms, created_at_ms, updated_at_ms) VALUES ($1, $2, 'registered', 'open', 1, 'runners', $3, $4, 1, 1, 1, 1)",
        )
        .bind(universe_id)
        .bind(format!("check-{case}"))
        .bind(name)
        .bind(connected)
        .execute(store.pool())
        .await;
        assert_eq!(
            violated_constraint(inserted).as_deref(),
            Some(if case == "duplicate" {
                "environments_registration_name_idx"
            } else {
                "environments_source_fields"
            }),
            "{case}"
        );
    }

    // A waiting environment has no connection to record, and its routes
    // are not live.
    assert!(
        store
            .mark_registered_connected(MarkRegisteredConnected {
                environment_id: build_box.clone(),
                daemon_build: test_build("1.0.0"),
                at_ms: 140,
            })
            .await
            .is_err()
    );
    let route = vec![(universe_id, "build-box".to_owned())];
    assert_eq!(
        store_pg::list_revoked_environment_routes(store.pool(), &route)
            .await
            .expect("routes of a waiting environment"),
        route
    );

    // The first identity binds and keeps the declared id; a second never
    // displaces it, and a secret that is not the key's live one binds
    // nothing.
    let (first, second) = (test_daemon_public_key(), test_daemon_public_key());
    assert!(matches!(
        store
            .bind_registered_environment(BindRegisteredEnvironment {
                secret_hash: environments::registration_key_hash("lsrk_not-this-key"),
                ..bind("build-box", &first, 200)
            })
            .await,
        Err(EnvironmentRegistryError::RegistrationKeyUnavailable { .. })
    ));
    let bound = store
        .bind_registered_environment(bind("build-box", &first, 200))
        .await
        .expect("bind");
    assert_eq!(bound.environment_id, build_box);
    let source = bound.registered().expect("registered");
    assert!(source.connected);
    assert_eq!(source.daemon_public_key.as_deref(), Some(first.as_str()));
    assert_eq!(source.registration_name.as_deref(), Some("runner-0"));
    assert_eq!(bound.display_name.as_deref(), Some("Build box"));
    assert_eq!(bound.daemon_build, Some(test_build("1.0.0")));
    assert_eq!(
        store
            .read_environment_by_daemon_public_key(&first)
            .await
            .expect("by daemon key"),
        Some(bound.clone())
    );
    assert_eq!(
        store_pg::list_revoked_environment_routes(store.pool(), &route)
            .await
            .expect("routes of a bound environment"),
        vec![]
    );
    assert_eq!(
        already_exists(
            store
                .bind_registered_environment(bind("build-box", &second, 210))
                .await
                .map(|_| ())
        ),
        "daemon_identity"
    );
    // Declaring again does not disturb the bound daemon.
    let (still_bound, outcome) = store
        .declare_registered_environment(DeclareRegisteredEnvironment {
            display_name: Some("Build box".to_owned()),
            metadata: [("team".to_owned(), "build".to_owned())].into(),
            ..declare("runners", "build-box", "runner-0", 220)
        })
        .await
        .expect("redeclare while bound");
    assert_eq!(outcome, DeclaredOutcome::Unchanged);
    assert_eq!(still_bound, bound);

    // An identity bound to one environment cannot also fill another.
    store
        .declare_registered_environment(declare("runners", "test-box", "runner-1", 230))
        .await
        .expect("declare a second");
    assert_eq!(
        already_exists(
            store
                .bind_registered_environment(bind("test-box", &first, 240))
                .await
                .map(|_| ())
        ),
        "daemon_identity"
    );

    // Declared environments count against the key, bound or not.
    store
        .declare_registered_environment(declare("runners", "spare-box", "runner-2", 250))
        .await
        .expect("declare a third");
    assert!(matches!(
        store
            .declare_registered_environment(declare("runners", "fourth-box", "runner-3", 260))
            .await,
        Err(EnvironmentRegistryError::RegistrationCapacityExhausted { limit: 3, .. })
    ));
    assert!(matches!(
        store
            .create_registered_environment(CreateRegisteredEnvironment {
                registration_key_id: runners.clone(),
                secret_hash: secrets["runners"].clone(),
                environment_id: EnvironmentId::new("self-registered"),
                daemon_public_key: test_daemon_public_key(),
                display_name: None,
                metadata: Default::default(),
                daemon_build: test_build("1.0.0"),
                created_at_ms: 260,
            })
            .await,
        Err(EnvironmentRegistryError::RegistrationCapacityExhausted { limit: 3, .. })
    ));

    // Release forgets the identity and keeps everything else.
    let (released, was_bound) = store
        .release_registered_environment(ReleaseRegisteredEnvironment {
            environment_id: build_box.clone(),
            released_at_ms: 300,
        })
        .await
        .expect("release");
    assert!(was_bound);
    assert_eq!(released.state, EnvironmentState::Open);
    let source = released.registered().expect("registered");
    assert!(source.awaits_daemon() && !source.connected);
    assert_eq!(source.registration_name.as_deref(), Some("runner-0"));
    assert_eq!(released.display_name.as_deref(), Some("Build box"));
    assert_eq!(released.daemon_build, None);
    assert_eq!(
        store
            .read_environment_by_daemon_public_key(&first)
            .await
            .expect("released identity"),
        None
    );
    let (_, was_bound) = store
        .release_registered_environment(ReleaseRegisteredEnvironment {
            environment_id: build_box.clone(),
            released_at_ms: 310,
        })
        .await
        .expect("release again");
    assert!(!was_bound);
    assert_eq!(
        store_pg::list_revoked_environment_routes(store.pool(), &route)
            .await
            .expect("routes of a released environment"),
        route
    );
    let rebound = store
        .bind_registered_environment(bind("build-box", &second, 320))
        .await
        .expect("rebind");
    assert_eq!(
        rebound
            .registered()
            .and_then(|source| source.daemon_public_key.clone()),
        Some(second.clone())
    );

    // The offline limit closes the machine that went away. The ones that
    // never arrived keep waiting, however long.
    store
        .mark_registered_disconnected(MarkRegisteredDisconnected {
            environment_id: build_box.clone(),
            at_ms: 400,
        })
        .await
        .expect("disconnect");
    let sweep = store
        .sweep_registered_environments(400 + 10 * 600_000)
        .await
        .expect("sweep");
    assert_eq!(
        sweep.closed,
        [(build_box.clone(), EnvironmentCloseReason::OfflineTimeout)]
    );
    for waiting in ["test-box", "spare-box"] {
        assert_eq!(
            store
                .read_environment(&EnvironmentId::new(waiting))
                .await
                .expect("read waiting")
                .state,
            EnvironmentState::Open,
            "{waiting}"
        );
    }

    // A closed environment gives its name back and keeps its id.
    assert_eq!(
        already_exists(
            store
                .declare_registered_environment(declare("runners", "build-box", "runner-0", 500))
                .await
                .map(|_| ())
        ),
        "environment"
    );
    let (replacement, outcome) = store
        .declare_registered_environment(declare("runners", "build-box-2", "runner-0", 500))
        .await
        .expect("declare under the freed name");
    assert_eq!(outcome, DeclaredOutcome::Created);
    assert_eq!(
        store
            .read_declared_environment(&runners, "runner-0")
            .await
            .expect("the name selects the open environment"),
        Some(replacement)
    );
    assert!(matches!(
        store
            .release_registered_environment(ReleaseRegisteredEnvironment {
                environment_id: build_box.clone(),
                released_at_ms: 510,
            })
            .await,
        Err(EnvironmentRegistryError::InvalidInput { .. })
    ));

    store_pg::delete_universe(store.pool(), universe_id)
        .await
        .expect("delete test universe");
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Postgres + MinIO env"]
async fn pg_live_registration_keys_rotate_update_and_resolve_live_secrets() {
    use environments::{
        CreateEnvironmentRegistrationKey, CreateRegisteredEnvironment,
        EnvironmentRegistrationKeyId, EnvironmentRegistrationKeyStore, RegisteredIdentityMode,
        RegistrationKeyPolicy, RegistrationKeySettings, RevokeEnvironmentRegistrationKey,
        RotateEnvironmentRegistrationKey, UpdateEnvironmentRegistrationKey, mint_registration_key,
        mint_registration_secret,
    };

    let store = live_store("environment-keys", 1024).await;
    let universe_id = store.config().universe_id;
    let key_id = EnvironmentRegistrationKeyId::new("rotating");
    let policy = |identity_mode| RegistrationKeyPolicy {
        display_name: "Rotating".to_owned(),
        identity_mode,
        max_active_environments: None,
        ephemeral_disconnect_grace_ms: None,
        offline_close_after_ms: None,
        declared_only: false,
        expires_at_ms: None,
    };
    let minted = mint_registration_key(
        key_id.clone(),
        policy(RegisteredIdentityMode::Persistent),
        1,
    )
    .expect("mint key");
    let created = store
        .create_registration_key(CreateEnvironmentRegistrationKey {
            secret_hash: minted.secret.secret_hash.clone(),
            record: minted.record.clone(),
        })
        .await
        .expect("create key");
    assert_eq!(created, minted.record);
    assert_eq!(
        store
            .resolve_registration_key(&minted.secret.secret_hash)
            .await
            .expect("resolve"),
        Some(created.clone())
    );
    assert_eq!(
        store_pg::find_registration_key_universe(store.pool(), &minted.secret.secret_hash)
            .await
            .expect("find universe"),
        Some(universe_id)
    );
    assert!(matches!(
        store
            .create_registration_key(CreateEnvironmentRegistrationKey {
                secret_hash: mint_registration_secret().secret_hash,
                record: minted.record.clone(),
            })
            .await,
        Err(EnvironmentRegistryError::AlreadyExists {
            kind: "environment_registration_key",
            ..
        })
    ));

    // Rotation retires the live secret and keeps the key.
    let rotated_secret = mint_registration_secret();
    let rotated = store
        .rotate_registration_key(RotateEnvironmentRegistrationKey {
            registration_key_id: key_id.clone(),
            secret_hash: rotated_secret.secret_hash.clone(),
            key_prefix: rotated_secret.key_prefix.clone(),
            rotated_at_ms: 10,
        })
        .await
        .expect("rotate");
    assert_eq!(rotated.key_prefix, rotated_secret.key_prefix);
    assert_eq!((rotated.created_at_ms, rotated.updated_at_ms), (1, 10));
    assert_eq!(
        store
            .read_registration_key(&key_id)
            .await
            .expect("read rotated"),
        rotated
    );
    assert_eq!(
        store
            .resolve_registration_key(&minted.secret.secret_hash)
            .await
            .expect("resolve retired"),
        None
    );
    assert_eq!(
        store
            .resolve_registration_key(&rotated_secret.secret_hash)
            .await
            .expect("resolve live"),
        Some(rotated.clone())
    );
    assert_eq!(
        store_pg::find_registration_key_universe(store.pool(), &minted.secret.secret_hash)
            .await
            .expect("find by retired secret"),
        None
    );
    // An admission that resolved the key before the rotation committed
    // presents the retired secret: refused inside the key-locked
    // transaction. The live secret admits.
    let admit = |secret_hash: &str| CreateRegisteredEnvironment {
        registration_key_id: key_id.clone(),
        secret_hash: secret_hash.to_owned(),
        environment_id: EnvironmentId::new("rotating-pod"),
        daemon_public_key: test_daemon_public_key(),
        display_name: None,
        metadata: Default::default(),
        daemon_build: test_build("1.0.0"),
        created_at_ms: 12,
    };
    assert!(matches!(
        store
            .create_registered_environment(admit(&minted.secret.secret_hash))
            .await,
        Err(EnvironmentRegistryError::RegistrationKeyUnavailable {
            reason: "rotated",
            ..
        })
    ));
    assert_eq!(
        store
            .create_registered_environment(admit(&rotated_secret.secret_hash))
            .await
            .expect("admit with the live secret")
            .state,
        EnvironmentState::Open
    );
    assert!(matches!(
        store
            .rotate_registration_key(RotateEnvironmentRegistrationKey {
                registration_key_id: key_id.clone(),
                secret_hash: minted.secret.secret_hash.clone(),
                key_prefix: minted.secret.key_prefix.clone(),
                rotated_at_ms: 11,
            })
            .await,
        Err(EnvironmentRegistryError::AlreadyExists {
            kind: "environment_registration_key_secret",
            ..
        })
    ));

    // Updates replace the editable policy; the identity mode bounds it.
    let updated = store
        .update_registration_key(UpdateEnvironmentRegistrationKey {
            registration_key_id: key_id.clone(),
            settings: RegistrationKeySettings {
                display_name: "Renamed".to_owned(),
                max_active_environments: Some(5),
                ephemeral_disconnect_grace_ms: None,
                offline_close_after_ms: Some(60_000),
                declared_only: false,
                expires_at_ms: Some(1_000_000),
            },
            updated_at_ms: 20,
        })
        .await
        .expect("update");
    assert_eq!(updated.display_name, "Renamed");
    assert_eq!(updated.offline_close_after_ms, Some(60_000));
    assert_eq!(updated.updated_at_ms, 20);
    assert_eq!(
        store
            .read_registration_key(&key_id)
            .await
            .expect("read updated"),
        updated
    );
    let ephemeral_id = EnvironmentRegistrationKeyId::new("ephemeral");
    let ephemeral = mint_registration_key(
        ephemeral_id.clone(),
        policy(RegisteredIdentityMode::Ephemeral),
        1,
    )
    .expect("mint ephemeral key");
    store
        .create_registration_key(CreateEnvironmentRegistrationKey {
            secret_hash: ephemeral.secret.secret_hash.clone(),
            record: ephemeral.record.clone(),
        })
        .await
        .expect("create ephemeral key");
    assert!(matches!(
        store
            .update_registration_key(UpdateEnvironmentRegistrationKey {
                registration_key_id: ephemeral_id,
                settings: RegistrationKeySettings {
                    display_name: "Ephemeral".to_owned(),
                    max_active_environments: None,
                    ephemeral_disconnect_grace_ms: None,
                    offline_close_after_ms: Some(60_000),
                    declared_only: false,
                    expires_at_ms: None,
                },
                updated_at_ms: 21,
            })
            .await,
        Err(EnvironmentRegistryError::InvalidInput { .. })
    ));
    assert_eq!(
        store
            .list_registration_keys()
            .await
            .expect("list keys")
            .len(),
        2
    );

    // Revocation is idempotent and stops rotation; resolve still answers so
    // the caller can refuse with the reason.
    let revoked = store
        .revoke_registration_key(RevokeEnvironmentRegistrationKey {
            registration_key_id: key_id.clone(),
            revoked_at_ms: 30,
        })
        .await
        .expect("revoke");
    assert_eq!(revoked.revoked_at_ms, Some(30));
    assert_eq!(
        store
            .revoke_registration_key(RevokeEnvironmentRegistrationKey {
                registration_key_id: key_id.clone(),
                revoked_at_ms: 40,
            })
            .await
            .expect("revoke again")
            .revoked_at_ms,
        Some(30)
    );
    assert!(matches!(
        store
            .rotate_registration_key(RotateEnvironmentRegistrationKey {
                registration_key_id: key_id.clone(),
                secret_hash: mint_registration_secret().secret_hash,
                key_prefix: "lsrk_revoked".to_owned(),
                rotated_at_ms: 50,
            })
            .await,
        Err(EnvironmentRegistryError::RegistrationKeyUnavailable {
            reason: "revoked",
            ..
        })
    ));
    assert!(
        store
            .resolve_registration_key(&rotated_secret.secret_hash)
            .await
            .expect("resolve revoked key")
            .is_some_and(|key| key.revoked_at_ms == Some(30))
    );
    delete_fixture_universe(&store).await;
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Postgres + MinIO env"]
async fn pg_live_concurrent_provider_replacements_never_merge_disjoint_sets() {
    let store = live_store("concurrent-provider-bindings", 1024).await;
    let universe = store.config().universe_id;
    let a = bound_test_provider(&store, "first").await;
    let b = bound_test_provider(&store, "second").await;
    store
        .replace_provider_bindings(universe, Default::default(), 3)
        .await
        .unwrap();
    let (left, right) = tokio::join!(
        store.replace_provider_bindings(universe, [a.clone()].into(), 4),
        store.replace_provider_bindings(universe, [b.clone()].into(), 5)
    );
    let (left, right) = (left.unwrap(), right.unwrap());
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].provider_id, a);
    assert_eq!(right.len(), 1);
    assert_eq!(right[0].provider_id, b);
    let final_set = store.list_provider_bindings(universe).await.unwrap();
    assert!(final_set == left || final_set == right);
    delete_fixture_universe(&store).await;
    store.delete_provider(&a).await.unwrap();
    store.delete_provider(&b).await.unwrap();
}

/// Gateways end the routes of a machine when its environment changes. Taking a provider
/// away changes no environment, so it has to say which ones it concerns.
#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Postgres + MinIO env"]
async fn pg_live_taking_a_provider_away_announces_its_open_environments() {
    use environments::OpenEnvironment;
    use store_pg::changes::ChangeKind;

    let store = live_store("provider-taken-away", 1024).await;
    let universe_id = store.config().universe_id;
    let taken = bound_test_provider(&store, "taken").await;
    let kept = bound_test_provider(&store, "kept").await;
    let mut announced = Vec::new();
    for (name, provider_id, opens) in [
        ("first", &taken, true),
        ("second", &taken, true),
        ("unopened", &taken, false),
        ("other", &kept, true),
    ] {
        let created = store
            .create_environment(create_environment(provider_id, name, name, 100))
            .await
            .unwrap();
        if opens {
            store
                .open_environment(OpenEnvironment {
                    environment_id: created.environment_id,
                    daemon_build: test_build("1.0.0"),
                    at_ms: 101,
                })
                .await
                .unwrap();
        }
        announced.push((
            store
                .changes()
                .subscribe(universe_id, ChangeKind::Environment, name),
            opens && provider_id == &taken,
        ));
    }
    let mut check = |case: &str, taken_away: bool| {
        for (changes, concerned) in &mut announced {
            assert_eq!(
                changes.has_changed().unwrap(),
                taken_away && *concerned,
                "{case}"
            );
            changes.mark_unchanged();
        }
    };
    let both = || std::collections::BTreeSet::from([taken.clone(), kept.clone()]);

    store
        .delete_provider_binding(universe_id, &taken)
        .await
        .unwrap();
    check("deleted", true);
    store
        .replace_provider_bindings(universe_id, both(), 102)
        .await
        .unwrap();
    check("given back", false);
    store
        .replace_provider_bindings(universe_id, both(), 103)
        .await
        .unwrap();
    check("the same", false);
    store
        .replace_provider_bindings(universe_id, [kept.clone()].into(), 104)
        .await
        .unwrap();
    check("left out", true);

    delete_fixture_universe(&store).await;
    store.delete_provider(&taken).await.unwrap();
    store.delete_provider(&kept).await.unwrap();
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Postgres + MinIO env"]
async fn pg_live_application_routes_require_one_open_target_and_a_bound_credential() {
    use environments::{
        IngressAccess, ObservedTarget, OpenEnvironment, RecordTargetObservation, TargetPhase,
    };

    let store = live_store("application-routes", 1024).await;
    let universe_id = store.config().universe_id;
    let provider_id = bound_test_provider(&store, "applications").await;
    let origin = format!("https://{universe_id}.apps.example");
    let open = async |name: &str| {
        let created = store
            .create_environment(create_environment(&provider_id, name, name, 100))
            .await
            .unwrap();
        store
            .record_target_observation(RecordTargetObservation {
                environment_id: created.environment_id.clone(),
                provider_target_id: Some(ProviderTargetId::new(name).unwrap()),
                observed: ObservedTarget {
                    phase: TargetPhase::Active,
                    power: None,
                    message: None,
                    mounts: Vec::new(),
                    network: None,
                    observed_at_ms: 101,
                },
                public_endpoint: Some(origin.clone()),
                ingress_access: Some(IngressAccess::Universe),
                observed_at_ms: 101,
            })
            .await
            .unwrap();
        store
            .open_environment(OpenEnvironment {
                environment_id: created.environment_id,
                daemon_build: test_build("1.0.0"),
                at_ms: 102,
            })
            .await
            .unwrap()
    };
    let first = open("first").await;
    let lookup = async || store.application_route_target(&origin).await.unwrap();
    assert!(lookup().await.is_none());
    store
        .put_provider(PutEnvironmentProvider {
            provider_id: provider_id.clone(),
            display_name: None,
            controller_endpoint: EnvironmentEndpoint::parse("wss://provider.example/control")
                .unwrap(),
            data_route_base: None,
            credential: ProviderCredentialChange::Set(SecretValue::new("application-secret")),
            updated_at_ms: 103,
        })
        .await
        .unwrap();
    let route = lookup().await.unwrap();
    assert_eq!(route.universe_id, universe_id);
    assert_eq!(route.environment_id, first.environment_id);
    assert_eq!(route.target_id.as_str(), "first");
    assert_eq!(route.access, IngressAccess::Universe);
    assert_eq!(route.credential.expose(), "application-secret");
    assert_eq!(
        route.data_route_base.as_str(),
        "wss://provider.example/routes"
    );
    assert!(
        store
            .application_route_target(&format!("{origin}:8443"))
            .await
            .unwrap()
            .is_none()
    );

    let duplicate = open("duplicate").await;
    assert!(lookup().await.is_none());
    store
        .begin_close_environment(BeginCloseEnvironment {
            environment_id: duplicate.environment_id,
            reason: EnvironmentCloseReason::Requested,
            at_ms: 104,
        })
        .await
        .unwrap();
    assert!(lookup().await.is_some());
    let original = store.list_provider_bindings(universe_id).await.unwrap();
    let ids = std::collections::BTreeSet::from([provider_id.clone()]);
    assert_eq!(
        store
            .replace_provider_bindings(universe_id, ids.clone(), 105)
            .await
            .unwrap(),
        original
    );
    assert!(matches!(
        store
            .replace_provider_bindings(
                universe_id,
                [EnvironmentProviderId::new("missing")].into(),
                106
            )
            .await,
        Err(EnvironmentRegistryError::NotFound { .. })
    ));
    assert!(lookup().await.is_some());
    assert!(
        store
            .replace_provider_bindings(universe_id, Default::default(), 107)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(lookup().await.is_none());
    assert_eq!(
        store
            .read_environment(&first.environment_id)
            .await
            .unwrap()
            .state,
        EnvironmentState::Open
    );
    let restored = store
        .replace_provider_bindings(universe_id, ids, 108)
        .await
        .unwrap();
    assert_eq!(restored[0].created_at_ms, 108);
    assert!(lookup().await.is_some());
    store
        .delete_provider_binding(universe_id, &provider_id)
        .await
        .unwrap();
    assert!(lookup().await.is_none());
    delete_fixture_universe(&store).await;
    store.delete_provider(&provider_id).await.unwrap();
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Postgres + MinIO env"]
async fn pg_live_environment_deployment_queries_find_work_and_revoked_routes() {
    use environments::{ObservedTarget, OpenEnvironment, RecordTargetObservation, TargetPhase};

    let store = live_store("environment-deployment-queries", 1024).await;
    let universe_id = store.config().universe_id;
    let provider_id = bound_test_provider(&store, "deployment-queries").await;
    let opened = store
        .create_environment(create_environment(
            &provider_id,
            "deployment-opened",
            "deployment-opened",
            100,
        ))
        .await
        .expect("create opened environment");
    let closing = store
        .create_environment(create_environment(
            &provider_id,
            "deployment-closing",
            "deployment-closing",
            100,
        ))
        .await
        .expect("create closing environment");
    store
        .begin_close_environment(BeginCloseEnvironment {
            environment_id: closing.environment_id.clone(),
            reason: EnvironmentCloseReason::Requested,
            at_ms: 100,
        })
        .await
        .expect("begin close");
    assert!(
        store_pg::list_universes_with_environment_work(store.pool(), 10_000_000)
            .await
            .expect("universes with work")
            .contains(&universe_id)
    );

    // Revoked routes: gone or not open rows, and rows whose binding is
    // disabled.
    store
        .record_target_observation(RecordTargetObservation {
            environment_id: opened.environment_id.clone(),
            provider_target_id: Some(
                ProviderTargetId::new("deployment-target").expect("target id"),
            ),
            observed: ObservedTarget {
                phase: TargetPhase::Active,
                power: None,
                message: None,
                mounts: Vec::new(),
                network: None,
                observed_at_ms: 0,
            },
            public_endpoint: None,
            ingress_access: None,
            observed_at_ms: 101,
        })
        .await
        .expect("observe opened");
    store
        .open_environment(OpenEnvironment {
            environment_id: opened.environment_id.clone(),
            daemon_build: test_build("1.0.0"),
            at_ms: 102,
        })
        .await
        .expect("open opened");
    assert!(
        store_pg::list_universes_with_open_provisioned_environments(store.pool())
            .await
            .expect("universes with open provisioned environments")
            .contains(&universe_id)
    );
    let routes = vec![
        (universe_id, opened.environment_id.as_str().to_owned()),
        (universe_id, closing.environment_id.as_str().to_owned()),
        (universe_id, "deployment-missing".to_owned()),
    ];
    assert_eq!(
        store_pg::list_revoked_environment_routes(store.pool(), &routes)
            .await
            .expect("revoked routes"),
        vec![
            (universe_id, closing.environment_id.as_str().to_owned()),
            (universe_id, "deployment-missing".to_owned()),
        ]
    );
    store
        .delete_provider_binding(universe_id, &provider_id)
        .await
        .expect("unbind with an open environment");
    assert!(
        store_pg::list_revoked_environment_routes(store.pool(), &routes)
            .await
            .expect("revoked routes after unbinding")
            .contains(&(universe_id, opened.environment_id.as_str().to_owned()))
    );

    store_pg::delete_universe(store.pool(), universe_id)
        .await
        .expect("delete test universe");
    store
        .delete_provider(&provider_id)
        .await
        .expect("delete test provider");
}

// ---------------------------------------------------------------------------
// Credential vaults
// ---------------------------------------------------------------------------

/// A unique shared vault handle, so reruns against one database never meet
/// a vault an earlier run left behind.
fn vault_handle(prefix: &str) -> String {
    format!("{prefix}-{}", &Uuid::new_v4().simple().to_string()[..12])
}

/// A new shared vault, and a store serving its credentials on `store`'s pool
/// and secrets key.
async fn shared_vault(store: &PgStore, prefix: &str) -> PgStore {
    let (vault, created) = store_pg::create_vault(
        store.pool(),
        None,
        &vault_handle(prefix),
        None,
        &Default::default(),
    )
    .await
    .expect("create shared vault");
    assert!(created);
    store.for_vault(vault.vault_id)
}

async fn retrievable_credential(store: &PgStore, credential_id: &str) -> CredentialId {
    let secret_id = SecretId::new(format!("{credential_id}_value"));
    store
        .put_secret(PutSecretRecord {
            secret_id: secret_id.clone(),
            secret_kind: SECRET_KIND_STATIC_TOKEN.to_owned(),
            value: SecretValue::new("token"),
            created_at_ms: 1,
        })
        .await
        .expect("put credential value");
    store
        .create_credential(token_credential(
            credential_id,
            credentials::CredentialExposure::Retrievable,
            None,
            Some(secret_id),
        ))
        .await
        .expect("create retrievable credential")
        .credential_id
}

fn token_credential(
    credential_id: &str,
    exposure: credentials::CredentialExposure,
    audience: Option<&str>,
    access_token_secret: Option<SecretId>,
) -> CreateCredentialRecord {
    CreateCredentialRecord {
        credential_id: CredentialId::new(credential_id),
        provider_id: "static".to_owned(),
        provider_kind: CredentialProviderKind::StaticToken,
        exposure,
        created_by: api::Attribution::Local,
        display_name: None,
        subject_hint: None,
        scopes: Vec::new(),
        audience: audience.map(str::to_owned),
        access_token_secret,
        refresh_token_secret: None,
        oauth_client: None,
        expires_at_ms: None,
        status: CredentialStatus::Active,
        metadata: serde_json::json!({}),
        created_at_ms: 1,
    }
}

/// A model API key provider declared without its key.
async fn model_api_key_provider(
    store: &PgStore,
    provider_id: &str,
    bindable: Option<bool>,
) -> credentials::CredentialProviderId {
    use credentials::{
        CreateCredentialProviderRecord, CredentialProviderConfig, CredentialProviderStatus,
        CredentialProviderStore as _, ModelApiKeyConfig,
    };
    store
        .create_credential_provider(CreateCredentialProviderRecord {
            provider_id: credentials::CredentialProviderId::new(provider_id),
            display_name: None,
            config: CredentialProviderConfig::ModelApiKey(ModelApiKeyConfig::default()),
            credential_secret: None,
            status: CredentialProviderStatus::Active,
            bindable,
            created_at_ms: 1,
        })
        .await
        .expect("create model provider")
        .provider_id
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Postgres + MinIO env"]
async fn pg_live_vault_lists_keep_their_order_and_take_only_shared_vaults() {
    use store_pg::{PgStoreError, UNIVERSE_VAULTS_MAX};

    let store = live_store("vault-lists", 1024).await;
    let other = live_store("vault-lists-other", 1024).await;
    let pool = store.pool();
    let universe_id = store.config().universe_id;

    // A universe starts with its own vault, which has its id.
    let own = store_pg::read_universe_vaults(pool, universe_id)
        .await
        .expect("read list");
    assert_eq!(own.len(), 1);
    assert_eq!(
        (
            own[0].vault_id,
            own[0].position,
            own[0].own,
            own[0].handle.as_deref()
        ),
        (universe_id, 0, true, None)
    );

    let metadata = std::collections::BTreeMap::from([("team".to_owned(), "research".to_owned())]);
    let first_handle = vault_handle("vault-lists-first");
    let (first, created) = store_pg::create_vault(
        pool,
        None,
        &first_handle,
        Some("Research shared"),
        &metadata,
    )
    .await
    .expect("create first vault");
    assert!(created);
    assert_eq!(first.display_name.as_deref(), Some("Research shared"));
    assert_eq!(first.metadata, metadata);
    let second = shared_vault(&store, "vault-lists-second").await;
    let third = shared_vault(&store, "vault-lists-third").await;
    let (second_id, third_id) = (second.config().vault_id, third.config().vault_id);

    // Creating again by handle returns the same vault; another id under the
    // handle, a universe's id, or a malformed handle is refused.
    let (again, created) =
        store_pg::create_vault(pool, None, &first_handle, None, &Default::default())
            .await
            .expect("create again");
    assert!(!created);
    assert_eq!(again.vault_id, first.vault_id);
    assert!(matches!(
        store_pg::create_vault(
            pool,
            Some(Uuid::new_v4()),
            &first_handle,
            None,
            &Default::default()
        )
        .await,
        Err(PgStoreError::VaultHandleTaken { .. })
    ));
    assert!(matches!(
        store_pg::create_vault(pool, Some(universe_id), &vault_handle("vault-lists-taken"), None, &Default::default()).await,
        Err(PgStoreError::VaultIdTaken { vault_id }) if vault_id == universe_id
    ));
    assert!(matches!(
        store_pg::create_vault(pool, None, "Not A Handle", None, &Default::default()).await,
        Err(PgStoreError::InvalidVault { .. })
    ));
    // And a universe cannot take a shared vault's id.
    assert!(matches!(
        store_pg::create_universe(pool, first.vault_id).await,
        Err(PgStoreError::UniverseIdTaken { universe_id }) if universe_id == first.vault_id
    ));

    // The list keeps the order it is given, and may be reordered.
    let list = store_pg::put_universe_vaults(pool, universe_id, &[second_id, first.vault_id])
        .await
        .expect("attach two vaults");
    assert_eq!(
        list.iter()
            .map(|entry| (entry.vault_id, entry.position, entry.own))
            .collect::<Vec<_>>(),
        vec![
            (universe_id, 0, true),
            (second_id, 1, false),
            (first.vault_id, 2, false),
        ]
    );
    assert_eq!(list[2].handle.as_deref(), Some(first_handle.as_str()));
    let list =
        store_pg::put_universe_vaults(pool, universe_id, &[first.vault_id, third_id, second_id])
            .await
            .expect("reorder and extend");
    assert_eq!(
        list.iter().map(|entry| entry.vault_id).collect::<Vec<_>>(),
        vec![universe_id, first.vault_id, third_id, second_id]
    );
    assert_eq!(
        store_pg::read_universe_vaults(pool, universe_id)
            .await
            .expect("read list"),
        list
    );
    assert!(
        store_pg::vault_attached(pool, universe_id, third_id)
            .await
            .unwrap()
    );
    assert!(
        store_pg::vault_attached(pool, universe_id, universe_id)
            .await
            .unwrap()
    );
    assert!(
        !store_pg::vault_attached(pool, universe_id, other.config().vault_id)
            .await
            .unwrap()
    );

    // Another universe's own vault is never attached; an unknown vault, a
    // repeated one, or too many are refused, and the list stays as it was.
    assert!(matches!(
        store_pg::put_universe_vaults(pool, universe_id, &[other.config().vault_id]).await,
        Err(PgStoreError::VaultNotShared { vault_id }) if vault_id == other.config().vault_id
    ));
    assert!(matches!(
        store_pg::put_universe_vaults(pool, universe_id, &[Uuid::new_v4()]).await,
        Err(PgStoreError::VaultNotFound { .. })
    ));
    assert!(matches!(
        store_pg::put_universe_vaults(pool, universe_id, &[second_id, second_id]).await,
        Err(PgStoreError::InvalidVault { .. })
    ));
    let too_many: Vec<Uuid> = (0..UNIVERSE_VAULTS_MAX).map(|_| Uuid::new_v4()).collect();
    assert!(matches!(
        store_pg::put_universe_vaults(pool, universe_id, &too_many).await,
        Err(PgStoreError::TooManyVaults {
            max: UNIVERSE_VAULTS_MAX
        })
    ));
    assert!(matches!(
        store_pg::put_universe_vaults(pool, Uuid::new_v4(), &[]).await,
        Err(PgStoreError::UniverseNotFound { .. })
    ));
    assert_eq!(
        store_pg::read_universe_vaults(pool, universe_id)
            .await
            .expect("read list"),
        list
    );

    // References resolve to shared vaults only.
    assert_eq!(
        store_pg::resolve_shared_vault(pool, &first_handle)
            .await
            .expect("by handle"),
        first.vault_id
    );
    assert_eq!(
        store_pg::resolve_shared_vault(pool, &first.vault_id.to_string())
            .await
            .expect("by id"),
        first.vault_id
    );
    assert!(matches!(
        store_pg::resolve_shared_vault(pool, &universe_id.to_string()).await,
        Err(PgStoreError::VaultNotFound { .. })
    ));

    // Shared vaults list by metadata, read with their universes, and change.
    let listed = store_pg::list_vaults(pool, &metadata)
        .await
        .expect("list by metadata");
    assert!(listed.iter().any(|vault| vault.vault_id == first.vault_id));
    assert!(listed.iter().all(|vault| vault.metadata == metadata));
    assert_eq!(
        store_pg::read_vault(pool, first.vault_id)
            .await
            .expect("read")
            .expect("shared vault")
            .universes,
        1
    );
    assert_eq!(
        store_pg::read_vault(pool, universe_id)
            .await
            .expect("read own"),
        None,
        "a universe's own vault is not a shared vault"
    );
    let renamed_handle = vault_handle("vault-lists-renamed");
    let renamed = store_pg::put_vault(pool, first.vault_id, Some(&renamed_handle), None, None)
        .await
        .expect("rename")
        .expect("shared vault");
    assert_eq!(renamed.handle, renamed_handle);
    assert_eq!(renamed.display_name.as_deref(), Some("Research shared"));
    assert_eq!(renamed.metadata, metadata);
    let second_handle = store_pg::read_vault(pool, second_id)
        .await
        .unwrap()
        .unwrap()
        .handle;
    assert!(matches!(
        store_pg::put_vault(pool, first.vault_id, Some(&second_handle), None, None).await,
        Err(PgStoreError::VaultHandleTaken { .. })
    ));

    // An attached vault cannot be deleted; a detached one can.
    assert!(matches!(
        store_pg::delete_vault(pool, first.vault_id).await,
        Err(PgStoreError::VaultAttached { universes: 1, .. })
    ));
    store_pg::put_universe_vaults(pool, universe_id, &[])
        .await
        .expect("detach every shared vault");
    for vault_id in [first.vault_id, second_id, third_id] {
        assert!(
            store_pg::delete_vault(pool, vault_id)
                .await
                .expect("delete")
        );
        assert_eq!(store_pg::read_vault(pool, vault_id).await.unwrap(), None);
    }
    assert!(!store_pg::delete_vault(pool, first.vault_id).await.unwrap());

    // A universe may start with shared vaults attached.
    let starter = shared_vault(&store, "vault-lists-starter").await;
    let created_id = Uuid::new_v4();
    assert!(
        store_pg::create_universe_with_configuration(
            pool,
            created_id,
            None,
            &Default::default(),
            false,
            None,
            &[starter.config().vault_id],
        )
        .await
        .expect("create universe with a shared vault")
    );
    assert_eq!(
        store_pg::read_universe_vaults(pool, created_id)
            .await
            .unwrap()
            .iter()
            .map(|entry| entry.vault_id)
            .collect::<Vec<_>>(),
        vec![created_id, starter.config().vault_id]
    );
    store_pg::delete_universe(pool, created_id).await.unwrap();
    assert!(
        store_pg::delete_vault(pool, starter.config().vault_id)
            .await
            .unwrap()
    );

    delete_fixture_universe(&store).await;
    delete_fixture_universe(&other).await;
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Postgres + MinIO env"]
async fn pg_live_a_shared_vault_whose_provider_header_names_its_credential_deletes_whole() {
    use credentials::{
        CreateCredentialProviderRecord, CredentialProviderConfig, CredentialProviderId,
        CredentialProviderStatus, CredentialProviderStore, ModelEndpointConfig,
        ModelEndpointOnlyConfig, RequestHeaderValue,
    };

    let store = live_store("vault-delete-cascade", 1024).await;
    let pool = store.pool();
    let shared = shared_vault(&store, "vault-delete-cascade").await;
    let vault_id = shared.config().vault_id;
    let credential_id = retrievable_credential(&shared, "cred_router").await;
    shared
        .create_credential_provider(CreateCredentialProviderRecord {
            provider_id: CredentialProviderId::new("model:router"),
            display_name: None,
            config: CredentialProviderConfig::ModelEndpoint(ModelEndpointOnlyConfig {
                endpoint: ModelEndpointConfig {
                    base_url: "https://router.example/v1".to_owned(),
                    headers: [(
                        "x-api-key".to_owned(),
                        RequestHeaderValue::Credential {
                            credential_id,
                            vault_id: None,
                        },
                    )]
                    .into(),
                    api_kinds: vec!["openai:completions".to_owned()],
                },
            }),
            credential_secret: None,
            status: CredentialProviderStatus::Active,
            bindable: None,
            created_at_ms: 10,
        })
        .await
        .expect("create provider whose header names the vault's credential");

    assert!(
        store_pg::delete_vault(pool, vault_id)
            .await
            .expect("delete the vault with its provider, header and credential")
    );
    for table in [
        "credentials_provider_headers",
        "credentials_providers",
        "credentials",
        "credentials_secrets",
    ] {
        let remaining: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT count(*) FROM {table} WHERE vault_id = $1"
        )))
        .bind(vault_id)
        .fetch_one(pool)
        .await
        .expect("count remaining rows");
        assert_eq!(remaining, 0, "{table} cascades with the vault");
    }
    assert_eq!(store_pg::read_vault(pool, vault_id).await.unwrap(), None);

    delete_fixture_universe(&store).await;
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Postgres + MinIO env"]
async fn pg_live_a_vault_attached_while_its_delete_waits_is_reported_attached() {
    let store = live_store("vault-delete-race", 1024).await;
    let universe_id = store.config().universe_id;
    let shared = shared_vault(&store, "vault-delete-race").await;
    let vault_id = shared.config().vault_id;
    // The attach, the delete and the watcher below each hold a connection.
    let database_url = env_or_dotenv_var("LIGHTSPEED_TEST_POSTGRES_URL").unwrap();
    let pool = PgPoolOptions::new()
        .max_connections(3)
        .connect(&database_url)
        .await
        .expect("connect to live Postgres");

    // An attach as the store makes one: lock the vault row for key share,
    // then write the list row. It stays open while the delete starts.
    let mut attach = pool.begin().await.expect("begin attach");
    let attach_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *attach)
        .await
        .unwrap();
    sqlx::query("SELECT vault_id FROM credentials_vaults WHERE vault_id = $1 FOR KEY SHARE")
        .bind(vault_id)
        .execute(&mut *attach)
        .await
        .expect("lock the vault for the attach");
    sqlx::query(
        "INSERT INTO credentials_universe_vaults (universe_id, vault_id, position) VALUES ($1, $2, 1)",
    )
    .bind(universe_id)
    .bind(vault_id)
    .execute(&mut *attach)
    .await
    .expect("attach the vault");

    let delete = tokio::spawn({
        let pool = pool.clone();
        async move { store_pg::delete_vault(&pool, vault_id).await }
    });
    // Commit the attach only once the delete waits on its lock.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let waiting: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity WHERE $1 = ANY(pg_blocking_pids(pid))",
        )
        .bind(attach_pid)
        .fetch_one(&pool)
        .await
        .unwrap();
        if waiting > 0 {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the delete never waited on the attach"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    attach.commit().await.expect("commit attach");

    assert!(matches!(
        delete.await.expect("join delete"),
        Err(store_pg::PgStoreError::VaultAttached { universes: 1, .. })
    ));
    assert_eq!(
        store_pg::read_vault(&pool, vault_id)
            .await
            .unwrap()
            .expect("the attached vault stays")
            .universes,
        1
    );

    store_pg::put_universe_vaults(&pool, universe_id, &[])
        .await
        .expect("detach");
    assert!(store_pg::delete_vault(&pool, vault_id).await.unwrap());
    delete_fixture_universe(&store).await;
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Postgres + MinIO env"]
async fn pg_live_a_vault_still_named_by_a_record_is_not_detached() {
    use environments::{EnvironmentVariableSource, EnvironmentVariableStore};
    use store_pg::PgStoreError;

    let store = live_store("vault-references", 1024).await;
    let pool = store.pool();
    let universe_id = store.config().universe_id;
    let shared = shared_vault(&store, "vault-references").await;
    let vault_id = shared.config().vault_id;
    store_pg::put_universe_vaults(pool, universe_id, &[vault_id])
        .await
        .expect("attach");

    // The credential is found through the list, first in the shared vault.
    let credential_id = retrievable_credential(&shared, "cred_tracker").await;
    assert_eq!(
        store_pg::find_credential_vault(pool, universe_id, credential_id.as_str())
            .await
            .unwrap(),
        Some(vault_id)
    );
    assert_eq!(
        store_pg::find_credential_vault(pool, universe_id, "cred_missing")
            .await
            .unwrap(),
        None
    );

    let mut server = put_mcp_server("tracker", McpServerStatus::Active);
    server.execution = mcp::McpExecution::Runtime;
    server.auth_policy = McpServerAuthPolicy::RequiredBearer;
    server.credential_id = Some(credential_id.clone());
    server.credential_vault_id = Some(vault_id);
    server.headers.insert(
        "x-api-key".to_owned(),
        credentials::RequestHeaderValue::Credential {
            credential_id: credential_id.clone(),
            vault_id: Some(vault_id),
        },
    );
    let written = store
        .put_server(server.clone(), None)
        .await
        .expect("server using a shared credential");
    assert_eq!(written.credential_vault_id, Some(vault_id));
    assert_eq!(written.headers["x-api-key"].vault_id(), Some(vault_id));

    let provider_id = bound_test_provider(&store, "vault-references").await;
    store
        .create_environment(create_environment(
            &provider_id,
            "vault-ref-request",
            "e1",
            3,
        ))
        .await
        .expect("create environment");
    store
        .put_variables(secret_variable(
            EnvironmentId::new("e1"),
            "TOKEN",
            EnvironmentVariableSource::Credential {
                credential_id: credential_id.clone(),
                vault_id,
            },
            4,
        ))
        .await
        .expect("bind a shared credential");

    // A universe's own credential of the same id comes first in the list,
    // but a stored reference keeps the vault it names.
    retrievable_credential(&store, credential_id.as_str()).await;
    assert_eq!(
        store_pg::find_credential_vault(pool, universe_id, credential_id.as_str())
            .await
            .unwrap(),
        Some(universe_id)
    );
    assert_eq!(
        store
            .read_server(&McpServerId::new("tracker"))
            .await
            .expect("read")
            .credential_vault_id,
        Some(vault_id)
    );

    // The credential cannot be deleted from the shared vault while used.
    assert!(matches!(
        shared.delete_credential(&credential_id).await,
        Err(CredentialRegistryError::Store { .. })
    ));

    // Detaching is refused and names every record that still uses it.
    let refused = store_pg::put_universe_vaults(pool, universe_id, &[])
        .await
        .expect_err("detach a vault in use");
    match refused {
        PgStoreError::VaultStillReferenced {
            vault_id: refused_vault,
            references,
        } => {
            assert_eq!(refused_vault, vault_id);
            assert_eq!(
                references,
                vec![
                    "MCP server tracker",
                    "MCP server tracker header x-api-key",
                    "environment e1 variable TOKEN",
                ]
            );
        }
        other => panic!("unexpected refusal: {other}"),
    }
    assert!(
        store_pg::vault_attached(pool, universe_id, vault_id)
            .await
            .unwrap()
    );

    // Once the records move off it, the vault detaches.
    store
        .delete_variable(&EnvironmentId::new("e1"), "TOKEN")
        .await
        .expect("unbind");
    store
        .delete_server(&McpServerId::new("tracker"))
        .await
        .expect("delete server");
    store_pg::put_universe_vaults(pool, universe_id, &[])
        .await
        .expect("detach");
    // And a record can no longer name it.
    assert!(matches!(
        store.put_server(server, None).await,
        Err(McpRegistryError::InvalidInput { message }) if message.contains("not attached")
    ));
    assert!(
        store_pg::delete_vault(pool, vault_id)
            .await
            .expect("delete vault")
    );
    delete_fixture_universe(&store).await;
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Postgres + MinIO env"]
async fn pg_live_a_shared_vault_holds_credentials_under_its_own_id() {
    use credentials::{
        CredentialProviderId, CredentialProviderStore, ReplaceCredentialProviderRecord,
        SHARED_VAULT_BROKERED_AUDIENCE_REQUIRED, TokenCredentialUpdate,
    };
    use store_pg::VaultKind;

    let store = live_store("vault-contents", 1024).await;
    let pool = store.pool();
    let universe_id = store.config().universe_id;
    let shared = shared_vault(&store, "vault-contents").await;
    let vault_id = shared.config().vault_id;
    assert_eq!(shared.config().universe_id, Uuid::nil());
    assert_eq!(store.require_active_vault().await.unwrap(), VaultKind::Own);
    assert_eq!(
        shared.require_active_vault().await.unwrap(),
        VaultKind::Shared
    );
    assert!(matches!(
        store.for_vault(Uuid::new_v4()).require_active_vault().await,
        Err(store_pg::PgStoreError::VaultNotFound { .. })
    ));

    // Values round-trip in the shared vault and stay out of the universe's.
    shared
        .put_secret(PutSecretRecord {
            secret_id: SecretId::new("authsec_shared"),
            secret_kind: SECRET_KIND_STATIC_TOKEN.to_owned(),
            value: SecretValue::new("shared-token"),
            created_at_ms: 1,
        })
        .await
        .expect("put shared secret");
    assert_eq!(
        shared
            .read_secret(&SecretId::new("authsec_shared"))
            .await
            .expect("read shared secret")
            .1
            .expose(),
        "shared-token"
    );
    assert!(matches!(
        store.read_secret(&SecretId::new("authsec_shared")).await,
        Err(CredentialRegistryError::SecretNotFound { .. })
    ));
    // The value is sealed under the vault's id: the same row moved to
    // another vault no longer opens.
    sqlx::query(
        "INSERT INTO credentials_secrets (vault_id, secret_id, secret_kind, key_id, nonce, ciphertext, created_at_ms, updated_at_ms)
         SELECT $1, secret_id, secret_kind, key_id, nonce, ciphertext, created_at_ms, updated_at_ms
         FROM credentials_secrets WHERE vault_id = $2 AND secret_id = 'authsec_shared'",
    )
    .bind(universe_id)
    .bind(vault_id)
    .execute(pool)
    .await
    .expect("copy the sealed row");
    assert!(matches!(
        store.read_secret(&SecretId::new("authsec_shared")).await,
        Err(CredentialRegistryError::Store { .. })
    ));

    // A brokered credential in a shared vault needs an audience; a
    // retrievable one does not, nor does a brokered one in a universe's own
    // vault.
    let brokered = credentials::CredentialExposure::Brokered;
    assert!(matches!(
        shared.create_credential(token_credential("cred_open", brokered, None, None)).await,
        Err(CredentialRegistryError::InvalidInput { message })
            if message == SHARED_VAULT_BROKERED_AUDIENCE_REQUIRED
    ));
    store
        .create_credential(token_credential("cred_open", brokered, None, None))
        .await
        .expect("an own vault takes a brokered credential without an audience");
    shared
        .create_credential(token_credential(
            "cred_open",
            credentials::CredentialExposure::Retrievable,
            None,
            None,
        ))
        .await
        .expect("a retrievable credential needs no audience");
    let audienced = shared
        .create_credential(token_credential(
            "cred_tracker",
            brokered,
            Some("https://tracker.example.com"),
            Some(SecretId::new("authsec_shared")),
        ))
        .await
        .expect("a brokered credential with an audience");
    let update = |audience: Option<&str>| TokenCredentialUpdate {
        access_token_secret: Some(SecretId::new("authsec_shared")),
        display_name: None,
        subject_hint: None,
        scopes: Vec::new(),
        audience: audience.map(str::to_owned),
        metadata: serde_json::json!({}),
        expires_at_ms: None,
        updated_at_ms: 2,
    };
    assert!(matches!(
        shared
            .update_token_credential(
                &audienced.credential_id,
                Some(&SecretId::new("authsec_shared")),
                update(None),
            )
            .await,
        Err(CredentialRegistryError::InvalidInput { .. })
    ));
    shared
        .update_token_credential(
            &audienced.credential_id,
            Some(&SecretId::new("authsec_shared")),
            update(Some("https://tracker.example.com/v2")),
        )
        .await
        .expect("change the audience")
        .expect("expected value matched");

    // A provider created without `bindable` takes its vault's default, and a
    // replacement without one keeps the stored setting.
    let own_provider = model_api_key_provider(&store, "model:own", None).await;
    assert!(
        store
            .read_credential_provider(&own_provider)
            .await
            .unwrap()
            .bindable
    );
    let shared_provider = model_api_key_provider(&shared, "model:openai", None).await;
    let stored = shared
        .read_credential_provider(&shared_provider)
        .await
        .unwrap();
    assert!(!stored.bindable);
    let mut allowed = ReplaceCredentialProviderRecord::from(stored.clone());
    allowed.bindable = Some(true);
    allowed.updated_at_ms = 5;
    assert!(
        shared
            .replace_credential_provider(allowed, None)
            .await
            .unwrap()
            .expect("replaced")
            .bindable
    );
    let mut kept = ReplaceCredentialProviderRecord::from(stored);
    kept.bindable = None;
    kept.display_name = Some("OpenAI".to_owned());
    kept.updated_at_ms = 6;
    let kept = shared
        .replace_credential_provider(kept, None)
        .await
        .unwrap()
        .expect("replaced");
    assert!(kept.bindable, "an unset bindable keeps the stored one");
    assert_eq!(kept.display_name.as_deref(), Some("OpenAI"));
    let explicit = model_api_key_provider(&shared, "model:bindable", Some(true)).await;
    assert!(
        shared
            .read_credential_provider(&explicit)
            .await
            .unwrap()
            .bindable
    );

    // A provider is found through the list: the shared one until the
    // universe declares its own.
    assert_eq!(
        store_pg::find_provider_vault(pool, universe_id, "model:openai")
            .await
            .unwrap(),
        None,
        "a vault the universe does not have is not searched"
    );
    store_pg::put_universe_vaults(pool, universe_id, &[vault_id])
        .await
        .expect("attach");
    assert_eq!(
        store_pg::find_provider_vault(pool, universe_id, "model:openai")
            .await
            .unwrap(),
        Some(vault_id)
    );
    model_api_key_provider(&store, "model:openai", None).await;
    assert_eq!(
        store_pg::find_provider_vault(pool, universe_id, "model:openai")
            .await
            .unwrap(),
        Some(universe_id)
    );
    assert_eq!(
        store
            .list_credential_providers()
            .await
            .unwrap()
            .iter()
            .map(|provider| provider.provider_id.clone())
            .collect::<Vec<_>>(),
        vec![
            CredentialProviderId::new("model:openai"),
            CredentialProviderId::new("model:own"),
        ],
        "a store lists its own vault only"
    );

    store_pg::put_universe_vaults(pool, universe_id, &[])
        .await
        .expect("detach");
    assert!(
        store_pg::delete_vault(pool, vault_id)
            .await
            .expect("delete vault")
    );

    // A universe being deleted takes no more credentials into its vault.
    store_pg::begin_universe_deletion(pool, universe_id, &api::Attribution::Local, 1)
        .await
        .expect("begin deletion");
    assert!(matches!(
        store.require_active_vault().await,
        Err(store_pg::PgStoreError::UniverseDeleted { .. })
    ));
    assert!(matches!(
        store
            .create_credential(token_credential("cred_late", brokered, None, None))
            .await,
        Err(CredentialRegistryError::Store { .. })
    ));
    delete_fixture_universe(&store).await;
}
