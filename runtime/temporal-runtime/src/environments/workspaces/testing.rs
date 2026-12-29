//! One connected folder without a machine, for tests of what waits for it.

use std::{collections::BTreeMap, sync::Arc, time::Duration};

use ::environments::{
    CreateExternalEnvironment, EnvironmentEndpoint, EnvironmentId, EnvironmentProvisionRequestId,
    EnvironmentStore as _, EnvironmentWorkspaceDraft, EnvironmentWorkspaceRecord,
    EnvironmentWorkspaceStore as _, FailWorkspaceSync, FinishWorkspaceSync,
    InMemoryEnvironmentRegistryStore, PutEnvironmentWorkspaces, ReplacedWorkspaceFile,
    VfsWorkspaceId, WorkspaceLimits, WorkspaceRefusedChange, WorkspaceSyncStatus, WorkspaceSynced,
    parse_folder_path,
};
use environment_protocol::data::folder::FolderAccess;
use harness::BlobRef;
use uuid::Uuid;
use vfs::{
    CommitWorkspace, CreateVfsWorkspaceRecord, InMemoryWorkspaceStore, NewRevision, RevisionAuthor,
    RevisionKind, VfsTotals, VfsWorkspaceStore as _,
};

use super::gate::FolderGate;

pub(crate) struct ConnectedFolder {
    store: Arc<InMemoryEnvironmentRegistryStore>,
    workspaces: Arc<InMemoryWorkspaceStore>,
    record: EnvironmentWorkspaceRecord,
}

impl ConnectedFolder {
    /// A folder on `environment_id` that was never complete.
    pub(crate) async fn new(environment_id: &str) -> Self {
        let workspace_id = VfsWorkspaceId::new("library");
        let workspaces = Arc::new(InMemoryWorkspaceStore::new());
        workspaces
            .create_workspace(CreateVfsWorkspaceRecord {
                workspace_id: workspace_id.clone(),
                display_name: None,
                base_snapshot_ref: None,
                head_snapshot_ref: BlobRef::from_bytes(b"tree"),
                head_totals: VfsTotals::default(),
                author: RevisionAuthor::System,
                created_at_ms: 1,
            })
            .await
            .unwrap();
        let store =
            Arc::new(InMemoryEnvironmentRegistryStore::new().with_workspaces(workspaces.clone()));
        let environment_id = EnvironmentId::new(environment_id);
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
            .unwrap();
        let record = store
            .put_connected_workspaces(PutEnvironmentWorkspaces {
                environment_id,
                workspaces: BTreeMap::from([(
                    workspace_id,
                    EnvironmentWorkspaceDraft {
                        path: Some(parse_folder_path("library").unwrap()),
                        access: FolderAccess::Edit,
                        description: None,
                        patterns: Vec::new(),
                        limits: WorkspaceLimits::default(),
                        metadata: BTreeMap::new(),
                    },
                )]),
                create_only: true,
                force: false,
                at_ms: 1,
            })
            .await
            .unwrap()
            .remove(0);
        Self {
            store,
            workspaces,
            record,
        }
    }

    pub(crate) fn gate(&self) -> FolderGate {
        FolderGate::new(Uuid::nil(), self.store.clone(), Arc::default())
            .waiting_for(Duration::from_millis(500))
    }

    pub(crate) fn record(&self) -> EnvironmentWorkspaceRecord {
        self.record.clone()
    }

    /// Somebody changes the workspace, so the folder is behind.
    pub(crate) async fn change(&self) {
        let head = self.head_revision().await;
        self.workspaces
            .commit_workspace(CommitWorkspace {
                workspace_id: self.record.workspace_id.clone(),
                expected_revision: Some(head),
                display_name: None,
                revisions: vec![NewRevision {
                    snapshot_ref: BlobRef::from_bytes(format!("tree {}", head + 1).as_bytes()),
                    totals: VfsTotals::default(),
                    kind: RevisionKind::Change,
                    author: RevisionAuthor::System,
                    source_revision: None,
                }],
                updated_at_ms: 2,
            })
            .await
            .unwrap();
    }

    /// How many syncs were asked for.
    pub(crate) async fn requested(&self) -> u64 {
        self.store
            .list_connected_workspaces(&self.record.environment_id)
            .await
            .unwrap()
            .remove(0)
            .sync
            .requested
    }

    async fn head_revision(&self) -> u64 {
        self.workspaces
            .read_workspace(&self.record.workspace_id)
            .await
            .unwrap()
            .revision
    }

    /// A sync is under way. What is asked for from now on needs another one.
    pub(crate) async fn begin(&self) -> EnvironmentWorkspaceRecord {
        self.store
            .begin_sync(&self.record.key(), Uuid::nil())
            .await
            .unwrap()
            .unwrap()
    }

    /// A sync finishes.
    pub(crate) async fn complete(&self) {
        self.complete_with(Vec::new(), Vec::new()).await;
    }

    /// A sync finds nothing to do, so the machine keeps its state.
    pub(crate) async fn complete_unchanged(&self) {
        let state = self.synced_state().await;
        self.finish(Some(state), Vec::new(), Vec::new()).await;
    }

    async fn synced_state(&self) -> u64 {
        let records = self
            .store
            .list_connected_workspaces(&self.record.environment_id)
            .await
            .unwrap();
        records[0].sync.synced.as_ref().unwrap().state
    }

    /// The same, with something that the machine could not change, and with news.
    pub(crate) async fn complete_with(
        &self,
        refused: Vec<WorkspaceRefusedChange>,
        replaced: Vec<ReplacedWorkspaceFile>,
    ) {
        self.finish(None, refused, replaced).await;
    }

    async fn finish(
        &self,
        state: Option<u64>,
        refused: Vec<WorkspaceRefusedChange>,
        replaced: Vec<ReplacedWorkspaceFile>,
    ) {
        let started = self.begin().await;
        self.finish_begun(started, state, refused, replaced).await;
    }

    /// The sync that [`Self::begin`] started finishes.
    pub(crate) async fn complete_begun(&self, started: EnvironmentWorkspaceRecord) {
        self.finish_begun(started, None, Vec::new(), Vec::new())
            .await;
    }

    async fn finish_begun(
        &self,
        started: EnvironmentWorkspaceRecord,
        state: Option<u64>,
        refused: Vec<WorkspaceRefusedChange>,
        replaced: Vec<ReplacedWorkspaceFile>,
    ) {
        let recorded = self
            .store
            .finish_sync(FinishWorkspaceSync {
                environment_id: started.environment_id.clone(),
                workspace_id: started.workspace_id.clone(),
                connection: started.connection,
                epoch: started.sync.epoch,
                answers: started.sync.requested,
                all_saved: true,
                synced: WorkspaceSynced {
                    state: state.unwrap_or(started.sync.epoch),
                    revision: self.head_revision().await,
                    snapshot_ref: BlobRef::from_bytes(b"tree"),
                },
                folder_path: "/work/library".to_owned(),
                left_behind: Vec::new(),
                refused,
                replaced,
                at_ms: 2,
            })
            .await
            .unwrap();
        assert!(recorded);
    }

    /// Every sync fails with `message` until somebody changes something.
    pub(crate) async fn stop(&self, message: &str) {
        let revision = self.head_revision().await;
        // Also those that are still to come.
        self.fail(message, 100, Some(revision)).await;
    }

    /// One sync fails, and not because of the revision that it was to bring.
    pub(crate) async fn fail_in_passing(&self) {
        self.fail("busy", 0, None).await;
    }

    async fn fail(&self, message: &str, later: u64, revision: Option<u64>) {
        let started = self.begin().await;
        let recorded = self
            .store
            .fail_sync(FailWorkspaceSync {
                environment_id: started.environment_id.clone(),
                workspace_id: started.workspace_id.clone(),
                connection: started.connection,
                epoch: started.sync.epoch,
                answers: started.sync.requested + later,
                status: WorkspaceSyncStatus::Stopped,
                message: message.to_owned(),
                revision,
                replaced: Vec::new(),
                at_ms: 2,
            })
            .await
            .unwrap();
        assert!(recorded);
    }
}
