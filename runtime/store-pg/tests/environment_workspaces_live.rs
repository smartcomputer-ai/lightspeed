//! Connected workspaces against PostgreSQL.

use std::{collections::BTreeMap, sync::Arc, time::Duration};

use environment_protocol::data::folder::{FolderAccess, LeftBehind, LeftBehindReason};
use environments::{
    BeginCloseEnvironment, CreateEnvironment, CreateExternalEnvironment, EnvironmentCloseReason,
    EnvironmentEndpoint, EnvironmentId, EnvironmentProviderBindingStore, EnvironmentProviderId,
    EnvironmentProviderStore, EnvironmentProvisionRequestId, EnvironmentRegistryError,
    EnvironmentStore, EnvironmentTemplateId, EnvironmentWorkspaceDraft, EnvironmentWorkspaceRecord,
    EnvironmentWorkspaceStore, FailWorkspaceSync, FinishWorkspaceSync, ProviderCredentialChange,
    PutEnvironmentProvider, PutEnvironmentProviderBinding, PutEnvironmentWorkspaces,
    ReplacedBecause, ReplacedWorkspaceFile, SyncNeed, VfsWorkspaceId, WorkspaceLimits,
    WorkspaceRefusedChange, WorkspaceSyncStatus, WorkspaceSynced, parse_folder_path,
};
use harness::{
    SessionId,
    storage::{BlobStore, CreateSession, SessionStore},
};
use sqlx::postgres::PgPoolOptions;
use store_pg::{PgStore, PgStoreConfig, UnsyncedMachine, changes::ChangeKind};
use uuid::Uuid;
use vfs::{
    CommitWorkspace, CreateVfsWorkspaceRecord, NewRevision, RevisionAuthor, RevisionKind,
    VfsCatalogError, VfsTotals, VfsWorkspaceStore,
};

const LEASE: Duration = Duration::from_secs(15);

struct Fixture {
    store: PgStore,
    environment_id: EnvironmentId,
    owner: Uuid,
}

impl Fixture {
    /// An open environment and two workspaces, `library` and `notes`.
    async fn new() -> Self {
        let url = std::env::var("LIGHTSPEED_TEST_POSTGRES_URL").expect(
            "LIGHTSPEED_TEST_POSTGRES_URL must be set; run ./dev.sh infra and source scripts/dev/env.sh",
        );
        let pool = PgPoolOptions::new()
            .max_connections(8)
            .connect(&url)
            .await
            .expect("connect to live Postgres");
        PgStore::migrate(&pool).await.expect("migrate");
        let store = PgStore::new(pool, PgStoreConfig::new(Uuid::new_v4()));
        store.ensure_universe().await.expect("universe");
        let environment_id = EnvironmentId::new("machine");
        store
            .create_external_environment(CreateExternalEnvironment {
                request_id: EnvironmentProvisionRequestId::new("request"),
                environment_id: environment_id.clone(),
                endpoint: EnvironmentEndpoint::parse("ws://127.0.0.1:1").unwrap(),
                display_name: None,
                metadata: BTreeMap::new(),
                created_at_ms: 1,
            })
            .await
            .expect("environment");
        for id in ["library", "notes"] {
            let head = store.put_bytes(id.as_bytes().to_vec()).await.unwrap();
            store
                .create_workspace(CreateVfsWorkspaceRecord {
                    workspace_id: VfsWorkspaceId::new(id),
                    display_name: None,
                    base_snapshot_ref: None,
                    head_snapshot_ref: head,
                    head_totals: VfsTotals { files: 0, bytes: 0 },
                    author: RevisionAuthor::System,
                    created_at_ms: 1,
                })
                .await
                .expect("workspace");
        }
        Self {
            store,
            environment_id,
            owner: Uuid::new_v4(),
        }
    }

    fn machine(&self) -> UnsyncedMachine {
        UnsyncedMachine {
            universe_id: self.store.config().universe_id,
            environment_id: self.environment_id.clone(),
        }
    }

    async fn put(
        &self,
        workspaces: &[(&str, &str)],
    ) -> Result<Vec<EnvironmentWorkspaceRecord>, EnvironmentRegistryError> {
        self.store
            .put_connected_workspaces(PutEnvironmentWorkspaces {
                environment_id: self.environment_id.clone(),
                workspaces: workspaces
                    .iter()
                    .map(|(id, path)| {
                        (
                            VfsWorkspaceId::new(*id),
                            EnvironmentWorkspaceDraft {
                                path: Some(parse_folder_path(path).unwrap()),
                                access: FolderAccess::Edit,
                                description: Some(format!("the {id}")),
                                patterns: vec!["*.log".to_owned()],
                                limits: WorkspaceLimits::default(),
                                metadata: BTreeMap::from([("by".to_owned(), "test".to_owned())]),
                            },
                        )
                    })
                    .collect(),
                create_only: false,
                force: false,
                at_ms: 10,
            })
            .await
    }

    async fn lease(&self) {
        assert!(
            store_pg::acquire_sync_lease(self.store.pool(), &self.machine(), self.owner, LEASE)
                .await
                .unwrap()
        );
    }

    async fn begin(&self, record: &EnvironmentWorkspaceRecord) -> EnvironmentWorkspaceRecord {
        self.store
            .begin_sync(&record.key(), self.owner)
            .await
            .unwrap()
            .expect("the lease is held")
    }

    async fn finish(
        &self,
        record: &EnvironmentWorkspaceRecord,
        replaced: Vec<ReplacedWorkspaceFile>,
    ) -> FinishWorkspaceSync {
        FinishWorkspaceSync {
            environment_id: record.environment_id.clone(),
            workspace_id: record.workspace_id.clone(),
            connection: record.connection,
            epoch: record.sync.epoch,
            answers: record.sync.requested,
            all_saved: true,
            synced: WorkspaceSynced {
                state: record.sync.epoch,
                revision: 0,
                snapshot_ref: self.store.put_bytes(b"common".to_vec()).await.unwrap(),
            },
            folder_path: "/home/agent/library".to_owned(),
            left_behind: vec![LeftBehind {
                path: "node_modules".to_owned(),
                reason: LeftBehindReason::Generated,
                file_count: 7,
                file_count_truncated: false,
                unreported_change: false,
            }],
            refused: Vec::new(),
            replaced,
            at_ms: 100,
        }
    }

    async fn commit(&self, content: &str, expected_revision: u64) -> CommitWorkspace {
        CommitWorkspace {
            workspace_id: VfsWorkspaceId::new("library"),
            expected_revision: Some(expected_revision),
            display_name: None,
            revisions: vec![NewRevision {
                snapshot_ref: self
                    .store
                    .put_bytes(content.as_bytes().to_vec())
                    .await
                    .unwrap(),
                totals: VfsTotals { files: 0, bytes: 0 },
                kind: RevisionKind::Change,
                author: RevisionAuthor::System,
                source_revision: None,
            }],
            updated_at_ms: 300,
        }
    }

    async fn revision(&self) -> u64 {
        self.store
            .read_workspace(&VfsWorkspaceId::new("library"))
            .await
            .unwrap()
            .revision
    }

    async fn only_connection(&self) -> EnvironmentWorkspaceRecord {
        let mut records = self
            .store
            .list_connected_workspaces(&self.environment_id)
            .await
            .unwrap();
        assert_eq!(records.len(), 1);
        records.remove(0)
    }

    async fn delete(self) {
        assert!(
            store_pg::delete_universe(self.store.pool(), self.store.config().universe_id)
                .await
                .expect("a universe with connected workspaces can be deleted")
        );
    }
}

fn replaced(path: &str) -> ReplacedWorkspaceFile {
    ReplacedWorkspaceFile {
        path: path.to_owned(),
        because: ReplacedBecause::Changed,
        kept_revision: Some(4),
    }
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Postgres env"]
async fn pg_live_a_connection_is_stored_and_every_new_one_has_a_higher_number() {
    let fixture = Fixture::new().await;
    let store = &fixture.store;
    let written = fixture
        .put(&[("library", "skills"), ("notes", "/srv/notes")])
        .await
        .unwrap();
    let read = store
        .list_connected_workspaces(&fixture.environment_id)
        .await
        .unwrap();
    assert_eq!(read, written);
    assert!(matches!(
        fixture.put(&[("missing", "elsewhere")]).await,
        Err(EnvironmentRegistryError::NotFound {
            kind: "workspace",
            ..
        })
    ));

    let of_library = store
        .list_workspace_connections(&VfsWorkspaceId::new("library"))
        .await
        .unwrap();
    assert_eq!(of_library, read[..1]);
    let numbers = [read[0].connection, read[1].connection, i64::MAX as u64];
    let in_use = store.connections_in_use(&numbers).await.unwrap();
    assert_eq!(in_use.into_iter().collect::<Vec<_>>(), numbers[..2]);

    let first = read[0].key();
    assert!(
        store
            .remove_connected_workspace(&first, false)
            .await
            .unwrap()
    );
    let again = fixture.put(&[("library", "elsewhere")]).await.unwrap();
    assert!(again[0].connection > written[1].connection);
    // The earlier connection is nobody's any more.
    assert!(
        !store
            .remove_connected_workspace(&first, false)
            .await
            .unwrap()
    );
    assert!(matches!(
        store.set_disconnecting(&first, Some(LEASE)).await,
        Err(EnvironmentRegistryError::NotFound { .. })
    ));
    let key = again[0].key();
    assert!(!store.remove_connected_workspace(&key, true).await.unwrap());
    let ending = store
        .set_disconnecting(&again[0].key(), Some(LEASE))
        .await
        .unwrap();
    assert!(
        ending.disconnect_by_ms.is_some() && ending.has_open_save() && ending.has_open_request()
    );
    assert!(store.remove_connected_workspace(&key, true).await.unwrap());
    fixture.delete().await;
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Postgres env"]
async fn pg_live_a_new_environment_starts_with_its_workspaces_or_not_at_all() {
    let fixture = Fixture::new().await;
    let store = &fixture.store;
    let provider_id = EnvironmentProviderId::new(format!("p{}", Uuid::new_v4().simple()));
    store
        .put_provider(PutEnvironmentProvider {
            provider_id: provider_id.clone(),
            display_name: None,
            controller_endpoint: EnvironmentEndpoint::parse("ws://controller.test/control")
                .unwrap(),
            data_route_base: None,
            credential: ProviderCredentialChange::Keep,
            updated_at_ms: 1,
        })
        .await
        .unwrap();
    store
        .put_provider_binding(PutEnvironmentProviderBinding {
            universe_id: store.config().universe_id,
            provider_id: provider_id.clone(),
            updated_at_ms: 1,
        })
        .await
        .unwrap();
    let create = |id: &str, workspace: &str| CreateEnvironment {
        request_id: EnvironmentProvisionRequestId::new(id),
        environment_id: EnvironmentId::new(id),
        provider_id: provider_id.clone(),
        template_id: EnvironmentTemplateId::new("linux"),
        idle: None,
        display_name: None,
        metadata: BTreeMap::new(),
        variables: BTreeMap::new(),
        network: None,
        workspaces: BTreeMap::from([(
            VfsWorkspaceId::new(workspace),
            EnvironmentWorkspaceDraft {
                path: Some(parse_folder_path("skills").unwrap()),
                access: FolderAccess::Read,
                description: None,
                patterns: Vec::new(),
                limits: WorkspaceLimits::default(),
                metadata: BTreeMap::new(),
            },
        )]),
        created_at_ms: 5,
    };
    for _retry in 0..2 {
        store
            .create_environment(create("new", "library"))
            .await
            .unwrap();
    }
    let connected = store
        .list_connected_workspaces(&EnvironmentId::new("new"))
        .await
        .unwrap();
    assert_eq!(connected.len(), 1);
    assert_eq!(connected[0].access, FolderAccess::Read);
    // Nobody syncs a machine that is not there yet.
    let unsynced = store_pg::list_unsynced_machines(store.pool(), 10_000)
        .await
        .unwrap();
    assert!(
        !unsynced
            .iter()
            .any(|machine| machine.universe_id == store.config().universe_id)
    );

    assert!(matches!(
        store.create_environment(create("other", "missing")).await,
        Err(EnvironmentRegistryError::NotFound {
            kind: "workspace",
            ..
        })
    ));
    assert!(
        store
            .read_environment(&EnvironmentId::new("other"))
            .await
            .is_err()
    );
    fixture.delete().await;
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Postgres env"]
async fn pg_live_a_connected_workspace_is_kept_until_the_environment_closes() {
    let fixture = Fixture::new().await;
    let store = &fixture.store;
    fixture.put(&[("library", "skills")]).await.unwrap();
    let library = VfsWorkspaceId::new("library");
    match store.delete_workspace(&library).await {
        Err(VfsCatalogError::Connected { environments, .. }) => {
            assert_eq!(environments, ["machine"]);
        }
        other => panic!("{other:?}"),
    }
    store
        .begin_close_environment(BeginCloseEnvironment {
            environment_id: fixture.environment_id.clone(),
            reason: EnvironmentCloseReason::Requested,
            at_ms: 20,
        })
        .await
        .unwrap();
    assert!(
        store
            .list_connected_workspaces(&fixture.environment_id)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(matches!(
        fixture.put(&[("library", "skills")]).await,
        Err(EnvironmentRegistryError::InvalidInput { .. })
    ));
    store.delete_workspace(&library).await.unwrap();
    fixture.delete().await;
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Postgres env"]
async fn pg_live_a_process_that_was_paused_longer_than_its_lease_changes_nothing() {
    let fixture = Fixture::new().await;
    let store = &fixture.store;
    let pool = store.pool();
    let machine = fixture.machine();
    let record = fixture
        .put(&[("library", "skills")])
        .await
        .unwrap()
        .remove(0);
    let key = record.key();
    let unsynced = async || {
        store_pg::list_unsynced_machines(pool, 10_000)
            .await
            .unwrap()
            .contains(&machine)
    };
    assert!(unsynced().await);
    assert_eq!(store.begin_sync(&key, fixture.owner).await.unwrap(), None);

    fixture.lease().await;
    let other = Uuid::new_v4();
    let take_over = async || {
        store_pg::acquire_sync_lease(pool, &machine, other, LEASE)
            .await
            .unwrap()
    };
    assert!(!take_over().await);
    assert!(!unsynced().await);
    let slow = fixture.begin(&record).await;
    let slow_epoch = slow.sync.epoch;
    let first = fixture.commit("first", 0).await;
    assert!(
        store
            .commit_sync(&key, slow_epoch, fixture.owner, first)
            .await
            .unwrap()
            .is_some()
    );

    // Its lease runs out in the middle of the sync. Nobody has taken over yet.
    store_pg::renew_sync_leases(pool, fixture.owner, Duration::ZERO)
        .await
        .unwrap();
    let outdated = fixture.commit("outdated", 1).await;
    let commit_outdated = async |epoch: u64| {
        store
            .commit_sync(&key, epoch, fixture.owner, outdated.clone())
            .await
            .unwrap()
    };
    assert_eq!(commit_outdated(slow_epoch).await, None);
    assert!(unsynced().await);

    // Now somebody has, and has started the next sync.
    assert!(take_over().await);
    assert!(
        store_pg::renew_sync_leases(pool, fixture.owner, LEASE)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(store.begin_sync(&key, fixture.owner).await.unwrap(), None);
    let current = store.begin_sync(&key, other).await.unwrap().unwrap();
    assert_eq!(commit_outdated(slow_epoch).await, None);
    assert_eq!(commit_outdated(current.sync.epoch).await, None);
    assert_eq!(fixture.revision().await, 1);
    assert!(!store.advance_sync(&key, slow_epoch, 50).await.unwrap());
    let late = fixture.finish(&slow, vec![replaced("a.md")]).await;
    assert!(!store.finish_sync(late).await.unwrap());
    assert_eq!(fixture.only_connection().await, current);

    // The new owner goes on, and an earlier sync of its own is over too.
    let next = store.begin_sync(&key, other).await.unwrap().unwrap();
    for (epoch, committed) in [(current.sync.epoch, false), (next.sync.epoch, true)] {
        let commit = fixture.commit("second", 1).await;
        let result = store.commit_sync(&key, epoch, other, commit).await.unwrap();
        assert_eq!(result.is_some(), committed);
    }
    // A connection that ended doesn't write either.
    store.remove_connected_workspace(&key, false).await.unwrap();
    let commit = fixture.commit("third", 2).await;
    assert_eq!(
        store
            .commit_sync(&key, next.sync.epoch, other, commit)
            .await
            .unwrap(),
        None
    );
    assert_eq!(fixture.revision().await, 2);
    fixture.delete().await;
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Postgres env"]
async fn pg_live_a_commit_is_over_before_the_next_sync_starts() {
    let fixture = Fixture::new().await;
    let store = &fixture.store;
    let record = fixture
        .put(&[("library", "skills")])
        .await
        .unwrap()
        .remove(0);
    fixture.lease().await;
    let started = fixture.begin(&record).await;
    // Somebody holds the workspace, so the commit has checked its lease and waits.
    let mut holder = store.pool().begin().await.unwrap();
    sqlx::query("SELECT 1 FROM vfs_workspaces WHERE universe_id = $1 AND workspace_id = 'library' FOR UPDATE")
        .bind(store.config().universe_id)
        .execute(&mut *holder)
        .await
        .unwrap();
    let key = record.key();
    let commit = fixture.commit("content", 0).await;
    let commit = store.commit_sync(&key, started.sync.epoch, fixture.owner, commit);
    let next = async {
        tokio::time::sleep(Duration::from_millis(200)).await;
        let next = tokio::spawn({
            let (store, key, owner) = (store.clone(), key.clone(), fixture.owner);
            async move { store.begin_sync(&key, owner).await }
        });
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!next.is_finished(), "it must not start before the commit");
        holder.rollback().await.unwrap();
        next.await.unwrap().unwrap().unwrap();
        fixture.revision().await
    };
    let (committed, revision) = tokio::join!(commit, next);
    assert_eq!(committed.unwrap().unwrap().revision, 1);
    assert_eq!(revision, 1);
    fixture.delete().await;
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Postgres env"]
async fn pg_live_syncs_are_recorded_by_the_rules_of_the_domain() {
    let fixture = Fixture::new().await;
    let store = &fixture.store;
    let record = fixture
        .put(&[("library", "skills")])
        .await
        .unwrap()
        .remove(0);
    let key = record.key();
    fixture.lease().await;
    let mut expected = fixture.begin(&record).await;
    assert!(
        store
            .establish_folder(&key, expected.sync.epoch, "/home/agent/library")
            .await
            .unwrap()
    );
    let finish = fixture.finish(&expected, Vec::new()).await;
    assert!(store.finish_sync(finish.clone()).await.unwrap());
    assert!(expected.finish(&finish));
    assert_eq!(fixture.only_connection().await, expected);

    // The machine has a new disk.
    let mut expected = fixture.begin(&record).await;
    let earlier = expected.sync.epoch - 1;
    assert!(!store.forget_synced(&key, earlier, 150).await.unwrap());
    assert!(store.forget_synced(&key, earlier + 1, 150).await.unwrap());
    let stored = fixture.only_connection().await;
    assert_eq!(stored.sync.synced, None);
    assert!(stored.sync.left_behind.is_empty() && stored.needs_last_sync());
    let finish = fixture.finish(&expected, Vec::new()).await;
    assert!(store.finish_sync(finish.clone()).await.unwrap());
    assert!(expected.finish(&finish));
    expected.sync.since_ms = fixture.only_connection().await.sync.since_ms;
    assert_eq!(fixture.only_connection().await, expected);

    // The machine could not change everything, and not everything of it was saved.
    let mut expected = fixture.begin(&record).await;
    let mut incomplete = fixture.finish(&expected, Vec::new()).await;
    incomplete.all_saved = false;
    incomplete.refused = (0..5)
        .map(|index| WorkspaceRefusedChange {
            path: format!("{index}.md"),
            message: "Permission denied".to_owned(),
        })
        .collect();
    assert!(store.finish_sync(incomplete.clone()).await.unwrap());
    assert!(expected.finish(&incomplete));
    assert_eq!(expected.sync.status, WorkspaceSyncStatus::Waiting);
    assert_eq!(fixture.only_connection().await, expected);
    let mut expected = fixture.begin(&record).await;
    let finish = fixture.finish(&expected, Vec::new()).await;
    assert!(store.finish_sync(finish.clone()).await.unwrap());
    assert!(expected.finish(&finish));
    assert_eq!(fixture.only_connection().await, expected);

    let mut expected = fixture.begin(&record).await;
    let fail = FailWorkspaceSync {
        environment_id: key.environment_id.clone(),
        workspace_id: key.workspace_id.clone(),
        connection: key.connection,
        epoch: expected.sync.epoch,
        answers: expected.sync.requested,
        status: WorkspaceSyncStatus::Stopped,
        message: "the disk is full".to_owned(),
        revision: Some(9),
        replaced: Vec::new(),
        at_ms: 200,
    };
    assert!(store.fail_sync(fail.clone()).await.unwrap());
    assert!(expected.fail(&fail));
    assert_eq!(fixture.only_connection().await, expected);

    // The machine is asleep: whoever waits is told, but only by the owner.
    let requested = store
        .request_sync(
            &fixture.environment_id,
            std::slice::from_ref(&key.workspace_id),
            SyncNeed::Use,
        )
        .await
        .unwrap()[&key.workspace_id];
    for owner in [Uuid::new_v4(), fixture.owner] {
        store
            .suspend_syncs(
                &fixture.environment_id,
                owner,
                WorkspaceSyncStatus::Waiting,
                "the machine is asleep",
                true,
                300,
            )
            .await
            .unwrap();
        let sync = fixture.only_connection().await.sync;
        let told = owner == fixture.owner;
        assert_eq!(sync.failed >= requested, told);
        assert_eq!(sync.status == WorkspaceSyncStatus::Waiting, told);
        assert_eq!(sync.outdated_since_ms, Some(200));
        assert_eq!(sync.failed_revision.is_none(), told);
        assert_eq!(sync.away, told);
    }
    fixture.delete().await;
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Postgres env"]
async fn pg_live_a_command_learns_everything_with_one_query() {
    let fixture = Fixture::new().await;
    let store = &fixture.store;
    let look = async || {
        store
            .read_command_folders(&fixture.environment_id, None)
            .await
            .unwrap()
            .folders
    };
    assert!(look().await.is_empty());

    let record = fixture
        .put(&[("library", "skills")])
        .await
        .unwrap()
        .remove(0);
    fixture.lease().await;
    let never = look().await.remove(0);
    assert_eq!((never.synced, never.path.as_str()), (None, "skills"));

    let started = fixture.begin(&record).await;
    // A request during a sync is answered by the next one.
    let request = store
        .request_sync(
            &fixture.environment_id,
            std::slice::from_ref(&record.workspace_id),
            SyncNeed::Use,
        )
        .await
        .unwrap()[&record.workspace_id];
    assert!(request > started.sync.requested);
    store
        .finish_sync(fixture.finish(&started, Vec::new()).await)
        .await
        .unwrap();
    let folder = look().await.remove(0);
    assert!(folder.is_up_to_date());
    assert_eq!(folder.path, "/home/agent/library");
    assert!(folder.completed < request);

    store
        .commit_workspace(fixture.commit("next", 0).await)
        .await
        .unwrap();
    let folder = look().await.remove(0);
    assert!(!folder.is_up_to_date());
    assert_eq!(folder.head_revision, 1);
    assert!(!folder.may_lose_work, "node_modules stays behind");

    let started = fixture.begin(&record).await;
    let mut finish = fixture.finish(&started, Vec::new()).await;
    finish.left_behind[0].reason = LeftBehindReason::TooLarge;
    store.finish_sync(finish).await.unwrap();
    assert!(look().await.remove(0).may_lose_work);
    fixture.delete().await;
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Postgres env"]
async fn pg_live_each_session_hears_a_notice_once() {
    let fixture = Fixture::new().await;
    let store = &fixture.store;
    let environment_id = &fixture.environment_id;
    let record = fixture
        .put(&[("library", "skills")])
        .await
        .unwrap()
        .remove(0);
    fixture.lease().await;
    let sessions = [SessionId::new("one"), SessionId::new("two")];
    for session_id in &sessions {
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
            .expect("session");
    }
    let hear = async |session_id: &SessionId| {
        let seen = store
            .read_command_folders(environment_id, Some(session_id))
            .await
            .unwrap();
        store
            .hear_notices(
                environment_id,
                session_id,
                seen.heard_notice,
                seen.last_notice,
                false,
            )
            .await
            .unwrap()
            .into_iter()
            .flat_map(|notice| notice.replaced.files)
            .collect::<Vec<_>>()
    };
    let sync = async |path: &str| {
        let started = fixture.begin(&record).await;
        let finish = fixture.finish(&started, vec![replaced(path)]).await;
        assert!(store.finish_sync(finish).await.unwrap());
    };

    // What happened before a session's first command is not news for it.
    sync("before.md").await;
    assert!(hear(&sessions[0]).await.is_empty());
    sync("first.md").await;
    assert_eq!(hear(&sessions[0]).await, [replaced("first.md")]);
    assert!(hear(&sessions[0]).await.is_empty());
    assert!(hear(&sessions[1]).await.is_empty());
    sync("second.md").await;
    for session_id in &sessions {
        assert_eq!(hear(session_id).await, [replaced("second.md")]);
    }
    let told = async |session_id: &SessionId| {
        let session_id = Some(session_id);
        let looked = store.read_command_folders(environment_id, session_id).await;
        looked.unwrap().told_where_to_look
    };
    assert!(!told(&sessions[0]).await);
    for now in [true, false] {
        let heard = store.hear_notices(environment_id, &sessions[0], None, 0, now);
        heard.await.unwrap();
        assert!(told(&sessions[0]).await && !told(&sessions[1]).await);
    }
    // Whoever asks sees all of the last day, whether or not a session has heard it.
    assert!(store.list_notices(environment_id).await.unwrap().is_empty());
    let started = fixture.begin(&record).await;
    let mut finish = fixture.finish(&started, vec![replaced("today.md")]).await;
    finish.at_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let at_ms = finish.at_ms;
    assert!(store.finish_sync(finish).await.unwrap());
    let listed = store.list_notices(environment_id).await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].at_ms, at_ms);
    assert_eq!(listed[0].replaced.files, [replaced("today.md")]);
    // A caller that is no session of this universe is not remembered.
    assert!(hear(&SessionId::new("stranger")).await.is_empty());
    fixture.delete().await;
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Postgres env"]
async fn pg_live_the_state_of_the_last_sync_is_not_collected() {
    let fixture = Fixture::new().await;
    let store = &fixture.store;
    let record = fixture
        .put(&[("library", "skills")])
        .await
        .unwrap()
        .remove(0);
    fixture.lease().await;
    let started = fixture.begin(&record).await;
    let finish = fixture.finish(&started, Vec::new()).await;
    let common = finish.synced.snapshot_ref.clone();
    store.finish_sync(finish).await.unwrap();
    let is_candidate = async || {
        store
            .list_sweep_candidates(4_000_000_000_000, &[], 100)
            .await
            .unwrap()
            .iter()
            .any(|candidate| candidate.blob_ref == common)
    };
    assert!(!is_candidate().await);
    store
        .remove_connected_workspace(&record.key(), false)
        .await
        .unwrap();
    assert!(is_candidate().await);
    fixture.delete().await;
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Postgres env"]
async fn pg_live_a_sync_that_began_with_edit_changes_nothing_after_a_switch_to_read() {
    let fixture = Fixture::new().await;
    let store = &fixture.store;
    let record = fixture
        .put(&[("library", "skills")])
        .await
        .unwrap()
        .remove(0);
    fixture.lease().await;
    let started = fixture.begin(&record).await;
    store
        .put_connected_workspaces(PutEnvironmentWorkspaces {
            environment_id: fixture.environment_id.clone(),
            workspaces: BTreeMap::from([(
                record.workspace_id.clone(),
                EnvironmentWorkspaceDraft {
                    path: None,
                    access: FolderAccess::Read,
                    description: None,
                    patterns: Vec::new(),
                    limits: WorkspaceLimits::default(),
                    metadata: BTreeMap::new(),
                },
            )]),
            create_only: false,
            force: false,
            at_ms: 20,
        })
        .await
        .unwrap();
    let late = fixture.commit("from the machine", 0).await;
    let committed = store
        .commit_sync(&record.key(), started.sync.epoch, fixture.owner, late)
        .await
        .unwrap();
    assert_eq!(committed, None);
    assert_eq!(fixture.revision().await, 0);
    fixture.delete().await;
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Postgres env"]
async fn pg_live_a_forced_switch_to_read_is_a_new_connection_of_the_same_folder() {
    let fixture = Fixture::new().await;
    let store = &fixture.store;
    let record = fixture
        .put(&[("library", "skills")])
        .await
        .unwrap()
        .remove(0);
    fixture.lease().await;
    let started = fixture.begin(&record).await;
    let finish = fixture.finish(&started, Vec::new()).await;
    assert!(store.finish_sync(finish).await.unwrap());
    let under_way = fixture.begin(&record).await;
    let put = |access| PutEnvironmentWorkspaces {
        environment_id: fixture.environment_id.clone(),
        workspaces: BTreeMap::from([(
            record.workspace_id.clone(),
            EnvironmentWorkspaceDraft {
                path: None,
                access,
                description: None,
                patterns: Vec::new(),
                limits: WorkspaceLimits::default(),
                metadata: BTreeMap::new(),
            },
        )]),
        create_only: false,
        force: true,
        at_ms: 20,
    };
    let written = store
        .put_connected_workspaces(put(FolderAccess::Read))
        .await
        .unwrap()
        .remove(0);
    assert!(written.connection > record.connection);
    assert!(written.sync.established && written.sync.awaits_earlier_changes);
    assert_eq!(written.sync.synced, None);
    assert_eq!(
        written.sync.folder_path.as_deref(),
        Some("/home/agent/library")
    );
    assert_eq!(fixture.only_connection().await, written);
    let late = fixture.commit("from the machine", 0).await;
    let committed = store
        .commit_sync(&record.key(), under_way.sync.epoch, fixture.owner, late)
        .await
        .unwrap();
    assert_eq!(committed, None);
    // There is nothing to force any more.
    let again = store
        .put_connected_workspaces(put(FolderAccess::Read))
        .await
        .unwrap()
        .remove(0);
    assert_eq!(again.connection, written.connection);
    fixture.delete().await;
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Postgres env"]
async fn pg_live_a_folder_that_becomes_read_only_awaits_earlier_changes() {
    let fixture = Fixture::new().await;
    let store = &fixture.store;
    let switch = async |access| {
        let put = PutEnvironmentWorkspaces {
            environment_id: fixture.environment_id.clone(),
            workspaces: BTreeMap::from([(
                VfsWorkspaceId::new("library"),
                EnvironmentWorkspaceDraft {
                    path: None,
                    access,
                    description: None,
                    patterns: Vec::new(),
                    limits: WorkspaceLimits::default(),
                    metadata: BTreeMap::new(),
                },
            )]),
            create_only: false,
            force: false,
            at_ms: 20,
        };
        let written = store.put_connected_workspaces(put).await.unwrap().remove(0);
        assert_eq!(fixture.only_connection().await, written);
        written.sync.awaits_earlier_changes
    };
    fixture.put(&[("library", "skills")]).await.unwrap();
    // Nothing is on the machine yet.
    assert!(!switch(FolderAccess::Read).await);
    assert!(!switch(FolderAccess::Edit).await);
    fixture.lease().await;
    let started = fixture.begin(&fixture.only_connection().await).await;
    let finish = fixture.finish(&started, Vec::new()).await;
    assert!(store.finish_sync(finish).await.unwrap());
    assert!(switch(FolderAccess::Read).await);
    assert!(switch(FolderAccess::Read).await);
    assert!(!switch(FolderAccess::Edit).await);
    fixture.delete().await;
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Postgres env"]
async fn pg_live_the_steps_of_a_sync_are_no_changes_of_the_environment() {
    let fixture = Fixture::new().await;
    let store = &fixture.store;
    let universe = store.config().universe_id;
    let subscribe = |kind| {
        store
            .changes()
            .subscribe(universe, kind, fixture.environment_id.as_str())
    };
    let mut environment = subscribe(ChangeKind::Environment);
    let mut syncs = subscribe(ChangeKind::EnvironmentSync);
    let record = fixture
        .put(&[("library", "skills")])
        .await
        .unwrap()
        .remove(0);
    assert!(environment.has_changed().unwrap());
    environment.mark_unchanged();
    fixture.lease().await;
    let started = fixture.begin(&record).await;
    let key = record.key();
    let ids = std::slice::from_ref(&key.workspace_id);
    let mut check = |step: &str| {
        assert!(syncs.has_changed().unwrap(), "{step}");
        assert!(!environment.has_changed().unwrap(), "{step}");
        syncs.mark_unchanged();
    };
    store
        .request_sync(&fixture.environment_id, ids, SyncNeed::Use)
        .await
        .unwrap();
    check("request");
    store
        .advance_sync(&key, started.sync.epoch, 50)
        .await
        .unwrap();
    check("progress");
    let finish = fixture.finish(&started, Vec::new()).await;
    assert!(store.finish_sync(finish).await.unwrap());
    check("finish");
    store.set_disconnecting(&key, Some(LEASE)).await.unwrap();
    check("disconnecting");
    store.remove_connected_workspace(&key, true).await.unwrap();
    check("end");
    fixture.delete().await;
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Postgres env"]
async fn pg_live_disconnecting_lapses_if_nobody_finishes_it() {
    let fixture = Fixture::new().await;
    let store = &fixture.store;
    let record = fixture
        .put(&[("library", "skills")])
        .await
        .unwrap()
        .remove(0);
    let key = record.key();
    let short = Some(Duration::from_millis(50));
    store.set_disconnecting(&key, short).await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!store.remove_connected_workspace(&key, true).await.unwrap());
    let taken_back = store.set_disconnecting(&key, None).await.unwrap();
    assert_eq!(taken_back.disconnect_by_ms, None);
    let marked = store.set_disconnecting(&key, Some(LEASE)).await.unwrap();
    assert!(marked.has_open_save());
    assert!(store.remove_connected_workspace(&key, true).await.unwrap());
    fixture.delete().await;
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Postgres env"]
async fn pg_live_only_some_requests_need_everything_saved() {
    let fixture = Fixture::new().await;
    let store = &fixture.store;
    let record = fixture
        .put(&[("library", "skills")])
        .await
        .unwrap()
        .remove(0);
    let ids = std::slice::from_ref(&record.workspace_id);
    for (need, saves) in [
        (SyncNeed::Use, false),
        (SyncNeed::Save, true),
        (SyncNeed::Use, true),
    ] {
        store
            .request_sync(&fixture.environment_id, ids, need)
            .await
            .unwrap();
        assert_eq!(fixture.only_connection().await.has_open_save(), saves);
    }
    fixture.lease().await;
    let started = fixture.begin(&record).await;
    let finish = fixture.finish(&started, Vec::new()).await;
    assert!(store.finish_sync(finish).await.unwrap());
    let sync = fixture.only_connection().await;
    assert!(!sync.has_open_save() && !sync.has_open_request());

    // How long somebody waits already, whoever asks later.
    let age = async || {
        let looked = store
            .read_command_folders(&fixture.environment_id, None)
            .await
            .unwrap();
        looked.folders[0].request_age
    };
    let request = async || {
        store
            .request_sync(&fixture.environment_id, ids, SyncNeed::Use)
            .await
            .unwrap();
    };
    assert_eq!(age().await, None);
    request().await;
    tokio::time::sleep(Duration::from_millis(60)).await;
    request().await;
    let waited = age().await.unwrap();
    assert!(waited >= Duration::from_millis(60) && waited < Duration::from_secs(20));
    fixture.delete().await;
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Postgres env"]
async fn pg_live_notices_become_visible_in_their_order() {
    let fixture = Arc::new(Fixture::new().await);
    let records = fixture
        .put(&[("library", "skills"), ("notes", "notes")])
        .await
        .unwrap();
    fixture.lease().await;
    let writers = records.into_iter().map(|record| {
        let fixture = fixture.clone();
        tokio::spawn(async move {
            for round in 0..80 {
                let started = fixture.begin(&record).await;
                let files = vec![replaced(&format!("{round}"))];
                let finish = fixture.finish(&started, files).await;
                assert!(fixture.store.finish_sync(finish).await.unwrap());
            }
        })
    });
    let writers: Vec<_> = writers.collect();
    // What a command sees as the latest notice, and what it could read up to there.
    let mut seen: Vec<(i64, i64)> = Vec::new();
    while writers.iter().any(|writer| !writer.is_finished()) {
        let row: (Option<i64>, i64) = sqlx::query_as(
            "SELECT max(notice_id), count(*) FROM environment_workspace_notices WHERE universe_id = $1",
        )
        .bind(fixture.store.config().universe_id)
        .fetch_one(fixture.store.pool())
        .await
        .unwrap();
        seen.push((row.0.unwrap_or_default(), row.1));
    }
    for writer in writers {
        writer.await.unwrap();
    }
    for (last, count) in seen {
        let all: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM environment_workspace_notices WHERE universe_id = $1 AND notice_id <= $2",
        )
        .bind(fixture.store.config().universe_id)
        .bind(last)
        .fetch_one(fixture.store.pool())
        .await
        .unwrap();
        assert_eq!(count, all, "notices up to {last} turned up later");
    }
}
