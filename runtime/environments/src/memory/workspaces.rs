use std::{
    collections::BTreeSet,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use harness::SessionId;
use vfs::{CommitWorkspace, VfsCatalogError, VfsWorkspaceRecord, VfsWorkspaceStore};

use super::*;

/// Connected workspaces, with what belongs to them.
#[derive(Default)]
pub(super) struct Connections {
    records: BTreeMap<(EnvironmentId, VfsWorkspaceId), EnvironmentWorkspaceRecord>,
    last_connection: u64,
    notices: Vec<(EnvironmentId, WorkspaceNotice)>,
    last_notice: u64,
    heard: BTreeMap<(EnvironmentId, SessionId), u64>,
    told_where_to_look: BTreeSet<(EnvironmentId, SessionId)>,
    lease_owners: BTreeMap<EnvironmentId, Uuid>,
}

impl Connections {
    pub(super) fn insert_new(
        &mut self,
        request: &CreateEnvironment,
    ) -> Result<(), EnvironmentRegistryError> {
        let numbers = self.numbers(request.workspaces.len());
        for record in request.workspace_records(&numbers)? {
            self.store(record);
        }
        Ok(())
    }

    pub(super) fn end_all(&mut self, environment_id: &EnvironmentId) {
        self.records.retain(|(id, _), _| id != environment_id);
        self.notices.retain(|(id, _)| id != environment_id);
        self.heard.retain(|(id, _), _| id != environment_id);
        self.told_where_to_look
            .retain(|(id, _)| id != environment_id);
    }

    fn is_owner(&self, environment_id: &EnvironmentId, owner: Uuid) -> bool {
        self.lease_owners
            .get(environment_id)
            .is_none_or(|holder| *holder == owner)
    }

    fn numbers(&mut self, count: usize) -> Vec<u64> {
        (0..count)
            .map(|_| {
                self.last_connection += 1;
                self.last_connection
            })
            .collect()
    }

    fn store(&mut self, record: EnvironmentWorkspaceRecord) {
        self.records.insert(
            (record.environment_id.clone(), record.workspace_id.clone()),
            record,
        );
    }

    fn of(&self, environment_id: &EnvironmentId) -> Vec<EnvironmentWorkspaceRecord> {
        self.records
            .values()
            .filter(|record| record.environment_id == *environment_id)
            .cloned()
            .collect()
    }

    fn find(&mut self, key: &WorkspaceConnection) -> Option<&mut EnvironmentWorkspaceRecord> {
        self.records
            .get_mut(&(key.environment_id.clone(), key.workspace_id.clone()))
            .filter(|record| record.connection == key.connection)
    }

    fn add_notice(
        &mut self,
        environment_id: &EnvironmentId,
        workspace_id: &VfsWorkspaceId,
        replaced: &[ReplacedWorkspaceFile],
        at_ms: i64,
    ) {
        let Some(replaced) = ReplacedFiles::of(replaced) else {
            return;
        };
        let Some(record) = self
            .records
            .get(&(environment_id.clone(), workspace_id.clone()))
        else {
            return;
        };
        let folder_path = shown_path(record);
        self.last_notice += 1;
        self.notices.push((
            environment_id.clone(),
            WorkspaceNotice {
                id: self.last_notice,
                workspace_id: workspace_id.clone(),
                folder_path,
                replaced,
                at_ms,
            },
        ));
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |now| now.as_millis() as i64)
}

fn shown_path(record: &EnvironmentWorkspaceRecord) -> String {
    record
        .sync
        .folder_path
        .clone()
        .unwrap_or_else(|| folder_path_str(&record.path).to_owned())
}

type ChangeHook = Arc<dyn Fn(&EnvironmentId) + Send + Sync>;

/// The workspaces themselves, and who wants to know of changes.
#[derive(Clone, Default)]
pub(super) struct Surroundings {
    workspaces: Option<Arc<dyn VfsWorkspaceStore>>,
    changed: Option<ChangeHook>,
    folder_reads: Arc<AtomicU64>,
}

impl InMemoryEnvironmentRegistryStore {
    /// Where the workspaces are that environments are connected to. Without it, none
    /// exists.
    pub fn with_workspaces(mut self, workspaces: Arc<dyn VfsWorkspaceStore>) -> Self {
        self.surroundings.workspaces = Some(workspaces);
        self
    }

    /// Called after each write to a connection, as a database would notify.
    pub fn with_change_hook(
        mut self,
        changed: impl Fn(&EnvironmentId) + Send + Sync + 'static,
    ) -> Self {
        self.surroundings.changed = Some(Arc::new(changed));
        self
    }

    /// How often somebody has read the folders of an environment.
    pub fn folder_reads(&self) -> u64 {
        self.surroundings.folder_reads.load(Ordering::Relaxed)
    }

    /// Give the lease of an environment to `owner`. Until then, everybody may sync.
    pub fn set_sync_owner(&self, environment_id: &EnvironmentId, owner: Uuid) {
        if let Ok(mut state) = self.write_state() {
            state
                .connections
                .lease_owners
                .insert(environment_id.clone(), owner);
        }
    }

    fn connections_changed(&self, environment_id: &EnvironmentId) {
        if let Some(changed) = &self.surroundings.changed {
            changed(environment_id);
        }
    }

    async fn head_revision(
        &self,
        workspace_id: &VfsWorkspaceId,
    ) -> Result<u64, EnvironmentRegistryError> {
        let missing = || not_found("workspace", workspace_id);
        let workspaces = self.surroundings.workspaces.as_ref().ok_or_else(missing)?;
        match workspaces.read_workspace(workspace_id).await {
            Ok(workspace) => Ok(workspace.revision),
            Err(VfsCatalogError::NotFound { .. }) => Err(missing()),
            Err(error) => Err(EnvironmentRegistryError::Store {
                message: error.to_string(),
            }),
        }
    }

    fn change_connection<T>(
        &self,
        key: &WorkspaceConnection,
        change: impl FnOnce(&mut EnvironmentWorkspaceRecord) -> T,
    ) -> Result<Option<T>, EnvironmentRegistryError> {
        Ok(self.write_state()?.connections.find(key).map(change))
    }
}

#[async_trait]
impl EnvironmentWorkspaceStore for InMemoryEnvironmentRegistryStore {
    async fn put_connected_workspaces(
        &self,
        request: PutEnvironmentWorkspaces,
    ) -> Result<Vec<EnvironmentWorkspaceRecord>, EnvironmentRegistryError> {
        for workspace_id in request.workspaces.keys() {
            self.head_revision(workspace_id).await?;
        }
        let environment_id = request.environment_id.clone();
        let records = {
            let mut state = self.write_state()?;
            require_connectable(state.changeable(&environment_id)?)?;
            let connections = &mut state.connections;
            let existing = connections.of(&environment_id);
            let numbers = connections.numbers(request.workspaces.len());
            let records = request.records(&existing, &numbers)?;
            for record in &records {
                connections.store(record.clone());
            }
            records
        };
        self.connections_changed(&environment_id);
        Ok(records)
    }

    async fn list_connected_workspaces(
        &self,
        environment_id: &EnvironmentId,
    ) -> Result<Vec<EnvironmentWorkspaceRecord>, EnvironmentRegistryError> {
        Ok(self.read_state()?.connections.of(environment_id))
    }

    async fn list_workspace_connections(
        &self,
        workspace_id: &VfsWorkspaceId,
    ) -> Result<Vec<EnvironmentWorkspaceRecord>, EnvironmentRegistryError> {
        Ok(self
            .read_state()?
            .connections
            .records
            .values()
            .filter(|record| record.workspace_id == *workspace_id)
            .cloned()
            .collect())
    }

    async fn connections_in_use(
        &self,
        connections: &[u64],
    ) -> Result<BTreeSet<u64>, EnvironmentRegistryError> {
        Ok(self
            .read_state()?
            .connections
            .records
            .values()
            .map(|record| record.connection)
            .filter(|connection| connections.contains(connection))
            .collect())
    }

    async fn set_disconnecting(
        &self,
        connection: &WorkspaceConnection,
        within: Option<Duration>,
    ) -> Result<EnvironmentWorkspaceRecord, EnvironmentRegistryError> {
        let record = self
            .change_connection(connection, |record| {
                record.disconnect_by_ms = within.map(|within| now_ms() + within.as_millis() as i64);
                if within.is_some() {
                    record.sync.request(SyncNeed::Save, now_ms());
                }
                record.clone()
            })?
            .ok_or_else(|| connection_not_found(connection))?;
        self.connections_changed(&connection.environment_id);
        Ok(record)
    }

    async fn remove_connected_workspace(
        &self,
        connection: &WorkspaceConnection,
        only_if_disconnecting: bool,
    ) -> Result<bool, EnvironmentRegistryError> {
        let removed = {
            let mut state = self.write_state()?;
            let found = state
                .connections
                .find(connection)
                .is_some_and(|record| record.is_disconnecting(now_ms()) || !only_if_disconnecting);
            if found {
                state.connections.records.remove(&(
                    connection.environment_id.clone(),
                    connection.workspace_id.clone(),
                ));
            }
            found
        };
        if removed {
            self.connections_changed(&connection.environment_id);
        }
        Ok(removed)
    }

    async fn read_command_folders(
        &self,
        environment_id: &EnvironmentId,
        session_id: Option<&SessionId>,
    ) -> Result<CommandFolders, EnvironmentRegistryError> {
        self.surroundings
            .folder_reads
            .fetch_add(1, Ordering::Relaxed);
        let (records, last_notice, heard_notice, told_where_to_look) = {
            let state = self.read_state()?;
            let connections = &state.connections;
            let last_notice = connections
                .notices
                .iter()
                .filter(|(id, _)| id == environment_id)
                .map(|(_, notice)| notice.id)
                .max()
                .unwrap_or_default();
            let listener =
                session_id.map(|session_id| (environment_id.clone(), session_id.clone()));
            let heard = listener.as_ref().and_then(|it| connections.heard.get(it));
            let told = listener.is_some_and(|it| connections.told_where_to_look.contains(&it));
            let records = connections.of(environment_id);
            (records, last_notice, heard.copied(), told)
        };
        let mut folders = Vec::new();
        for record in records {
            let head_revision = self.head_revision(&record.workspace_id).await?;
            let request_age = record.has_open_request().then(|| {
                Duration::from_millis((now_ms() - record.sync.requested_since_ms).max(0) as u64)
            });
            let may_lose_work = record.sync.may_lose_work();
            folders.push(CommandFolder {
                path: shown_path(&record),
                workspace_id: record.workspace_id,
                connection: record.connection,
                access: record.access,
                status: record.sync.status,
                message: record.sync.message,
                outdated_since_ms: record.sync.outdated_since_ms,
                synced: record
                    .sync
                    .synced
                    .map(|synced| (synced.state, synced.revision)),
                head_revision,
                requested: record.sync.requested,
                completed: record.sync.completed,
                failed: record.sync.failed,
                failed_revision: record.sync.failed_revision,
                away: record.sync.away,
                may_lose_work,
                request_age,
            });
        }
        Ok(CommandFolders {
            folders,
            last_notice,
            heard_notice,
            told_where_to_look,
        })
    }

    async fn hear_notices(
        &self,
        environment_id: &EnvironmentId,
        session_id: &SessionId,
        heard: Option<u64>,
        through: u64,
        told_where_to_look: bool,
    ) -> Result<Vec<WorkspaceNotice>, EnvironmentRegistryError> {
        let mut state = self.write_state()?;
        let connections = &mut state.connections;
        let listener = (environment_id.clone(), session_id.clone());
        if told_where_to_look {
            connections.told_where_to_look.insert(listener.clone());
        }
        let last = connections.heard.entry(listener).or_default();
        *last = through.max(*last);
        let Some(heard) = heard else {
            return Ok(Vec::new());
        };
        Ok(connections
            .notices
            .iter()
            .filter(|(id, notice)| {
                id == environment_id && notice.id > heard && notice.id <= through
            })
            .map(|(_, notice)| notice.clone())
            .collect())
    }

    async fn list_notices(
        &self,
        environment_id: &EnvironmentId,
    ) -> Result<Vec<WorkspaceNotice>, EnvironmentRegistryError> {
        let state = self.read_state()?;
        let notices = state.connections.notices.iter().rev();
        Ok(notices
            .filter(|(id, _)| id == environment_id)
            .map(|(_, notice)| notice.clone())
            .collect())
    }

    async fn request_sync(
        &self,
        environment_id: &EnvironmentId,
        workspace_ids: &[VfsWorkspaceId],
        need: SyncNeed,
    ) -> Result<BTreeMap<VfsWorkspaceId, u64>, EnvironmentRegistryError> {
        let mut requests = BTreeMap::new();
        {
            let mut state = self.write_state()?;
            for workspace_id in workspace_ids {
                if let Some(record) = state
                    .connections
                    .records
                    .get_mut(&(environment_id.clone(), workspace_id.clone()))
                {
                    let request = record.sync.request(need, now_ms());
                    requests.insert(workspace_id.clone(), request);
                }
            }
        }
        self.connections_changed(environment_id);
        Ok(requests)
    }

    async fn begin_sync(
        &self,
        connection: &WorkspaceConnection,
        owner: Uuid,
    ) -> Result<Option<EnvironmentWorkspaceRecord>, EnvironmentRegistryError> {
        let mut state = self.write_state()?;
        let connections = &mut state.connections;
        if !connections.is_owner(&connection.environment_id, owner) {
            return Ok(None);
        }
        Ok(connections.find(connection).map(|record| {
            record.sync.epoch += 1;
            record.sync.away = false;
            record.clone()
        }))
    }

    async fn establish_folder(
        &self,
        connection: &WorkspaceConnection,
        epoch: u64,
        folder_path: &str,
    ) -> Result<bool, EnvironmentRegistryError> {
        Ok(self
            .change_connection(connection, |record| {
                let current = record.sync.epoch == epoch;
                if current {
                    record.sync.established = true;
                    record.sync.folder_path = Some(folder_path.to_owned());
                }
                current
            })?
            .unwrap_or(false))
    }

    async fn forget_synced(
        &self,
        connection: &WorkspaceConnection,
        epoch: u64,
        at_ms: i64,
    ) -> Result<bool, EnvironmentRegistryError> {
        let current = self
            .change_connection(connection, |record| {
                let current = record.sync.epoch == epoch;
                if current {
                    record.forget_synced(at_ms);
                }
                current
            })?
            .unwrap_or(false);
        if current {
            self.connections_changed(&connection.environment_id);
        }
        Ok(current)
    }

    async fn advance_sync(
        &self,
        connection: &WorkspaceConnection,
        epoch: u64,
        at_ms: i64,
    ) -> Result<bool, EnvironmentRegistryError> {
        let current = self
            .change_connection(connection, |record| {
                let current = record.sync.epoch == epoch;
                if current {
                    record.advance(at_ms);
                }
                current
            })?
            .unwrap_or(false);
        if current {
            self.connections_changed(&connection.environment_id);
        }
        Ok(current)
    }

    async fn commit_sync(
        &self,
        connection: &WorkspaceConnection,
        epoch: u64,
        owner: Uuid,
        commit: CommitWorkspace,
    ) -> Result<Option<VfsWorkspaceRecord>, VfsCatalogError> {
        let store_error = |error: EnvironmentRegistryError| VfsCatalogError::Store {
            message: error.to_string(),
        };
        let current = {
            let mut state = self.write_state().map_err(store_error)?;
            let connections = &mut state.connections;
            connections.is_owner(&connection.environment_id, owner)
                && connections
                    .find(connection)
                    .is_some_and(|record| record.sync.epoch == epoch)
        };
        let workspaces = self.surroundings.workspaces.as_ref().filter(|_| current);
        match workspaces {
            Some(workspaces) => workspaces.commit_workspace(commit).await.map(Some),
            None => Ok(None),
        }
    }

    async fn finish_sync(
        &self,
        request: FinishWorkspaceSync,
    ) -> Result<bool, EnvironmentRegistryError> {
        let key = request.key();
        let current = {
            let mut state = self.write_state()?;
            let connections = &mut state.connections;
            let current = connections
                .find(&key)
                .is_some_and(|record| record.finish(&request));
            if current {
                connections.add_notice(
                    &key.environment_id,
                    &key.workspace_id,
                    &request.replaced,
                    request.at_ms,
                );
            }
            current
        };
        if current {
            self.connections_changed(&key.environment_id);
        }
        Ok(current)
    }

    async fn fail_sync(
        &self,
        request: FailWorkspaceSync,
    ) -> Result<bool, EnvironmentRegistryError> {
        let key = request.key();
        let current = {
            let mut state = self.write_state()?;
            let connections = &mut state.connections;
            let current = connections
                .find(&key)
                .is_some_and(|record| record.fail(&request));
            if current {
                connections.add_notice(
                    &key.environment_id,
                    &key.workspace_id,
                    &request.replaced,
                    request.at_ms,
                );
            }
            current
        };
        if current {
            self.connections_changed(&key.environment_id);
        }
        Ok(current)
    }

    async fn suspend_syncs(
        &self,
        environment_id: &EnvironmentId,
        owner: Uuid,
        status: WorkspaceSyncStatus,
        message: &str,
        answer_requests: bool,
        at_ms: i64,
    ) -> Result<(), EnvironmentRegistryError> {
        let mut changed = false;
        {
            let mut state = self.write_state()?;
            let connections = &mut state.connections;
            if !connections.is_owner(environment_id, owner) {
                return Ok(());
            }
            for record in connections
                .records
                .values_mut()
                .filter(|record| record.environment_id == *environment_id)
            {
                let before = record.clone();
                record.suspend(status, message, at_ms);
                if answer_requests {
                    record.sync.failed = record.sync.failed.max(record.sync.requested);
                }
                changed |= *record != before;
            }
        }
        if changed {
            self.connections_changed(environment_id);
        }
        Ok(())
    }
}
