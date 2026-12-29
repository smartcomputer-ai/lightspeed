//! `environments/workspaces/*`: connect workspaces to an environment, look at their
//! state, and disconnect them.

use std::time::Duration;

use ::environments::{
    EnvironmentStore, EnvironmentWorkspaceDraft, EnvironmentWorkspaceRecord,
    EnvironmentWorkspaceStore, PutEnvironmentWorkspaces, SyncNeed, VfsWorkspaceId, WorkspaceLimits,
    WorkspaceSyncStatus, default_folder_path, folder_path_str, parse_folder_path,
};
use environment_protocol::data::folder::{FolderAccess, FolderPath, LeftBehindReason};
use store_pg::changes::{ChangeBus, ChangeKind, wait_for_change};
use tokio::{sync::watch, time::Instant};
use uuid::Uuid;
use vfs::{VfsCatalogError, VfsWorkspaceRecord, VfsWorkspaceStore};

use super::{super::*, notices::unsaved_text};

/// How long disconnecting waits for the last sync.
const LAST_SYNC_WAIT: Duration = Duration::from_secs(30);
/// Whoever asked takes it back himself, unless his process is gone.
const DISCONNECT_MARGIN: Duration = Duration::from_secs(5);
/// Until files that somebody writes right now are looked at again.
const UNSETTLED_PAUSE: Duration = Duration::from_millis(500);
/// Notifications can get lost.
const FALLBACK: Duration = Duration::from_secs(1);

impl EnvironmentService {
    pub(crate) fn workspaces(&self) -> EnvironmentWorkspaces<'_> {
        EnvironmentWorkspaces {
            universe_id: self.store.config().universe_id,
            environments: self.store.as_ref(),
            connections: self.store.as_ref(),
            workspaces: self.store.as_ref(),
            changes: self.store.changes(),
        }
    }
}

/// The connected workspaces of one universe's environments, over its stores.
#[derive(Clone, Copy)]
pub(crate) struct EnvironmentWorkspaces<'a> {
    pub(super) universe_id: Uuid,
    pub(super) environments: &'a dyn EnvironmentStore,
    pub(super) connections: &'a dyn EnvironmentWorkspaceStore,
    pub(super) workspaces: &'a dyn VfsWorkspaceStore,
    pub(super) changes: &'a ChangeBus,
}

impl EnvironmentWorkspaces<'_> {
    /// `environments/workspaces/put`: connect the named workspaces, all or none.
    pub(crate) async fn put(
        &self,
        params: EnvironmentWorkspacePutParams,
    ) -> Result<EnvironmentWorkspacePutResponse, AgentApiError> {
        let environment_id = parse_registry_environment_id(params.environment_id)?;
        let existing = self.records(&environment_id).await?;
        let workspaces = self.drafts(params.workspaces, &existing).await?;
        let deadline = Instant::now() + LAST_SYNC_WAIT;
        let read_only: Vec<_> = existing
            .iter()
            .filter(|record| {
                !params.create_only
                    && !params.force
                    && record.access == FolderAccess::Edit
                    // Then it is refused below.
                    && !record.is_disconnecting(crate::environments::lifecycle::clock_ms())
                    && workspaces
                        .get(&record.workspace_id)
                        .is_some_and(|draft| draft.access == FolderAccess::Read)
            })
            .collect();
        self.save_before_read_only(&environment_id, &read_only, deadline)
            .await?;
        let mut written = self
            .connections
            .put_connected_workspaces(PutEnvironmentWorkspaces {
                environment_id: environment_id.clone(),
                workspaces,
                create_only: params.create_only,
                force: params.force,
                at_ms: now_ms()?,
            })
            .await
            .map_err(map_environments_error)?;
        // The machine is there, so it hears at once that it may not change them any
        // more. If not, it hears it later.
        let mut changed = self.changes.subscribe(
            self.universe_id,
            ChangeKind::EnvironmentSync,
            environment_id.as_str(),
        );
        for record in &mut written {
            let changed_now = read_only.iter().any(|before| before.key() == record.key());
            if changed_now && record.sync.awaits_earlier_changes {
                let request = record.sync.requested;
                *record = self
                    .wait_for_sync(&mut changed, record.clone(), request, deadline, false)
                    .await?
                    .into_record();
            }
        }
        Ok(EnvironmentWorkspacePutResponse {
            workspaces: written.into_iter().map(workspace_view).collect(),
        })
    }

    /// `environments/workspaces/list`.
    pub(crate) async fn list(
        &self,
        params: EnvironmentWorkspaceListParams,
    ) -> Result<EnvironmentWorkspaceListResponse, AgentApiError> {
        let environment_id = parse_registry_environment_id(params.environment_id)?;
        self.environments
            .read_environment(&environment_id)
            .await
            .map_err(map_environments_error)?;
        Ok(EnvironmentWorkspaceListResponse {
            workspaces: self
                .records(&environment_id)
                .await?
                .into_iter()
                .map(workspace_view)
                .collect(),
        })
    }

    /// `vfs/workspaces/environments/list`.
    pub(crate) async fn list_environments(
        &self,
        params: VfsWorkspaceEnvironmentListParams,
    ) -> Result<VfsWorkspaceEnvironmentListResponse, AgentApiError> {
        let workspace_id = parse_workspace_id(params.workspace_id)?;
        self.read_workspace(&workspace_id).await?;
        let connections = self
            .connections
            .list_workspace_connections(&workspace_id)
            .await
            .map_err(map_environments_error)?;
        Ok(VfsWorkspaceEnvironmentListResponse {
            connections: connections.into_iter().map(workspace_view).collect(),
        })
    }

    /// `environments/workspaces/delete`: sync a last time, then disconnect.
    pub(crate) async fn delete(
        &self,
        params: EnvironmentWorkspaceDeleteParams,
    ) -> Result<EnvironmentWorkspaceDeleteResponse, AgentApiError> {
        let environment_id = parse_registry_environment_id(params.environment_id)?;
        let workspace_id = parse_workspace_id(params.workspace_id)?;
        let record = self
            .records(&environment_id)
            .await?
            .into_iter()
            .find(|record| record.workspace_id == workspace_id)
            .ok_or_else(|| {
                AgentApiError::not_found(format!(
                    "workspace {workspace_id} is not connected to environment {environment_id}"
                ))
            })?;
        let record = if params.force || !record.needs_last_sync() {
            self.connections
                .remove_connected_workspace(&record.key(), false)
                .await
                .map_err(map_environments_error)?;
            record
        } else {
            self.disconnect(record).await?
        };
        Ok(EnvironmentWorkspaceDeleteResponse {
            workspace: workspace_view(record),
        })
    }

    async fn disconnect(
        &self,
        record: EnvironmentWorkspaceRecord,
    ) -> Result<EnvironmentWorkspaceRecord, AgentApiError> {
        let key = record.key();
        let mut changed = self.changes.subscribe(
            self.universe_id,
            ChangeKind::EnvironmentSync,
            key.environment_id.as_str(),
        );
        let within = Some(LAST_SYNC_WAIT + DISCONNECT_MARGIN);
        let last = match self.connections.set_disconnecting(&key, within).await {
            Ok(record) => record,
            // Somebody else was faster.
            Err(error) if is_not_found(&error) => return Ok(record),
            Err(error) => return Err(map_environments_error(error)),
        };
        let request = last.sync.requested;
        let deadline = Instant::now() + LAST_SYNC_WAIT;
        // The loop ends the connection after the sync, so an answer alone is not enough.
        let (last, problem) = match self
            .wait_for_sync(&mut changed, last, request, deadline, true)
            .await?
        {
            Synced::Ended(last) | Synced::Answered(last) => return Ok(last),
            Synced::Not(last, problem) => (last, problem),
        };
        match self.connections.set_disconnecting(&key, None).await {
            Ok(_) => Err(AgentApiError::rejected(format!(
                "workspace {} stays connected, because its last sync was not possible: {}. Try again later, or disconnect it with force; what was changed on the machine and not synced then stays only there",
                key.workspace_id,
                problem.trim_end_matches('.')
            ))),
            // It got through in the last moment.
            Err(error) if is_not_found(&error) => Ok(last),
            Err(error) => Err(map_environments_error(error)),
        }
    }

    /// A folder that becomes read-only undoes what was changed in it. So its changes
    /// have to be in the workspace first, or the switch is refused. What a program
    /// writes in the moment between the two is kept by the first sync afterwards.
    async fn save_before_read_only(
        &self,
        environment_id: &::environments::EnvironmentId,
        records: &[&EnvironmentWorkspaceRecord],
        deadline: Instant,
    ) -> Result<(), AgentApiError> {
        let records: Vec<_> = records
            .iter()
            .filter(|record| record.needs_last_sync())
            .collect();
        if records.is_empty() {
            return Ok(());
        }
        let mut changed = self.changes.subscribe(
            self.universe_id,
            ChangeKind::EnvironmentSync,
            environment_id.as_str(),
        );
        let ids: Vec<_> = records
            .iter()
            .map(|record| record.workspace_id.clone())
            .collect();
        let requests = self
            .connections
            .request_sync(environment_id, &ids, SyncNeed::Save)
            .await
            .map_err(map_environments_error)?;
        for record in records {
            // One that has ended meanwhile is connected anew, or refused, by the write.
            let Some(request) = requests.get(&record.workspace_id) else {
                continue;
            };
            let synced = self
                .wait_for_sync(&mut changed, (**record).clone(), *request, deadline, false)
                .await?;
            if let Synced::Not(_, problem) = synced {
                return Err(AgentApiError::rejected(format!(
                    "workspace {} stays editable, because its changes on the machine could not be synced first: {}. Nothing was changed. Try again later, or switch with force; what was changed on the machine and not synced then doesn't count any more",
                    record.workspace_id,
                    problem.trim_end_matches('.')
                )));
            }
        }
        Ok(())
    }

    /// Wait until the sync with the number `request` is over and has saved everything,
    /// or with `until_ended`, until the connection has ended after it.
    async fn wait_for_sync(
        &self,
        changed: &mut watch::Receiver<u64>,
        mut last: EnvironmentWorkspaceRecord,
        mut request: u64,
        deadline: Instant,
        until_ended: bool,
    ) -> Result<Synced, AgentApiError> {
        let key = last.key();
        loop {
            changed.borrow_and_update();
            let current = self
                .records(&key.environment_id)
                .await?
                .into_iter()
                .find(|record| record.key() == key);
            match current {
                None => return Ok(Synced::Ended(last)),
                Some(record) => last = record,
            }
            if !until_ended && last.sync.completed >= request {
                return Ok(Synced::Answered(last));
            }
            let sync = &last.sync;
            let failed = sync.failed >= request;
            if failed && let Some(unsaved) = unsaved_text(&sync.left_behind) {
                let problem = format!("these files on the machine cannot be saved: {unsaved}");
                return Ok(Synced::Not(last, problem));
            }
            // Files that somebody writes right now are saved once he is done.
            let unsettled = failed && !sync.has_failed();
            let late = Instant::now() >= deadline;
            if late || (failed && !unsettled) {
                let problem = match &sync.message {
                    Some(message) if !unsettled => message.clone(),
                    _ if unsettled => "files in the folder keep changing".to_owned(),
                    _ if failed => "the sync failed".to_owned(),
                    _ => "the sync is not finished yet".to_owned(),
                };
                return Ok(Synced::Not(last, problem));
            }
            if unsettled {
                tokio::time::sleep(UNSETTLED_PAUSE).await;
                let ids = std::slice::from_ref(&key.workspace_id);
                let requests = self
                    .connections
                    .request_sync(&key.environment_id, ids, SyncNeed::Save)
                    .await
                    .map_err(map_environments_error)?;
                request = requests.get(&key.workspace_id).copied().unwrap_or(request);
                continue;
            }
            wait_for_change(changed, FALLBACK).await;
        }
    }

    /// What a caller sets, with a path for each new connection.
    pub(crate) async fn drafts(
        &self,
        inputs: BTreeMap<String, EnvironmentWorkspaceInput>,
        existing: &[EnvironmentWorkspaceRecord],
    ) -> Result<BTreeMap<VfsWorkspaceId, EnvironmentWorkspaceDraft>, AgentApiError> {
        let mut drafts = BTreeMap::new();
        let mut unnamed = Vec::new();
        let mut taken: Vec<FolderPath> =
            existing.iter().map(|record| record.path.clone()).collect();
        for (workspace_id, input) in inputs {
            let workspace_id = parse_workspace_id(workspace_id)?;
            let path = input
                .path
                .as_deref()
                .map(parse_folder_path)
                .transpose()
                .map_err(map_environments_error)?;
            let known = existing
                .iter()
                .any(|record| record.workspace_id == workspace_id);
            match &path {
                Some(path) if !known => taken.push(path.clone()),
                None if !known => unnamed.push(workspace_id.clone()),
                _ => {}
            }
            let defaults = WorkspaceLimits::default();
            let limits = input.limits.unwrap_or_default();
            let draft = EnvironmentWorkspaceDraft {
                path,
                access: match input.access {
                    EnvironmentWorkspaceAccess::Read => FolderAccess::Read,
                    EnvironmentWorkspaceAccess::Edit => FolderAccess::Edit,
                },
                description: clean_description(input.description),
                patterns: input.patterns,
                limits: WorkspaceLimits {
                    max_new_files: limits.max_new_files.unwrap_or(defaults.max_new_files),
                    max_new_bytes: limits.max_new_bytes.unwrap_or(defaults.max_new_bytes),
                    max_file_bytes: limits.max_file_bytes.unwrap_or(defaults.max_file_bytes),
                },
                metadata: input.metadata,
            };
            drafts.insert(workspace_id, draft);
        }
        for workspace_id in unnamed {
            let workspace = self.read_workspace(&workspace_id).await?;
            let path =
                default_folder_path(workspace.display_name.as_deref(), &workspace_id, &taken)
                    .map_err(map_environments_error)?;
            taken.push(path.clone());
            if let Some(draft) = drafts.get_mut(&workspace_id) {
                draft.path = Some(path);
            }
        }
        Ok(drafts)
    }

    async fn read_workspace(
        &self,
        workspace_id: &VfsWorkspaceId,
    ) -> Result<VfsWorkspaceRecord, AgentApiError> {
        self.workspaces
            .read_workspace(workspace_id)
            .await
            .map_err(|error| match error {
                VfsCatalogError::NotFound { .. } => {
                    AgentApiError::not_found(format!("workspace not found: {workspace_id}"))
                }
                error => AgentApiError::internal(error.to_string()),
            })
    }

    async fn records(
        &self,
        environment_id: &::environments::EnvironmentId,
    ) -> Result<Vec<EnvironmentWorkspaceRecord>, AgentApiError> {
        self.connections
            .list_connected_workspaces(environment_id)
            .await
            .map_err(map_environments_error)
    }
}

/// How waiting for a sync ended, with the connection as it was last seen.
enum Synced {
    Ended(EnvironmentWorkspaceRecord),
    Answered(EnvironmentWorkspaceRecord),
    /// It failed or takes too long, and why.
    Not(EnvironmentWorkspaceRecord, String),
}

impl Synced {
    fn into_record(self) -> EnvironmentWorkspaceRecord {
        match self {
            Self::Ended(record) | Self::Answered(record) | Self::Not(record, _) => record,
        }
    }
}

fn is_not_found(error: &::environments::EnvironmentRegistryError) -> bool {
    matches!(
        error,
        ::environments::EnvironmentRegistryError::NotFound { .. }
    )
}

fn parse_workspace_id(value: String) -> Result<VfsWorkspaceId, AgentApiError> {
    VfsWorkspaceId::try_new(value)
        .map_err(|error| AgentApiError::invalid_request(format!("invalid workspace id: {error}")))
}

fn workspace_view(record: EnvironmentWorkspaceRecord) -> EnvironmentWorkspaceView {
    let disconnecting = record.is_disconnecting(crate::environments::lifecycle::clock_ms());
    let sync = record.sync;
    EnvironmentWorkspaceView {
        environment_id: record.environment_id.to_string(),
        workspace_id: record.workspace_id.to_string(),
        access: match record.access {
            FolderAccess::Read => EnvironmentWorkspaceAccess::Read,
            FolderAccess::Edit => EnvironmentWorkspaceAccess::Edit,
        },
        path: folder_path_str(&record.path).to_owned(),
        folder_path: sync.folder_path,
        description: record.description,
        patterns: record.patterns,
        limits: EnvironmentWorkspaceLimitsView {
            max_new_files: record.limits.max_new_files,
            max_new_bytes: record.limits.max_new_bytes,
            max_file_bytes: record.limits.max_file_bytes,
        },
        metadata: record.metadata,
        sync: EnvironmentWorkspaceSyncView {
            status: match sync.status {
                WorkspaceSyncStatus::Syncing => EnvironmentWorkspaceSyncStatus::Syncing,
                WorkspaceSyncStatus::UpToDate => EnvironmentWorkspaceSyncStatus::UpToDate,
                WorkspaceSyncStatus::Waiting => EnvironmentWorkspaceSyncStatus::Waiting,
                WorkspaceSyncStatus::Stopped => EnvironmentWorkspaceSyncStatus::Stopped,
            },
            message: sync.message,
            since_ms: sync.since_ms,
            revision: sync.synced.map(|synced| synced.revision),
            synced_at_ms: sync.synced_at_ms,
            left_behind: sync
                .left_behind
                .into_iter()
                .map(|entry| EnvironmentWorkspaceLeftBehindView {
                    path: entry.path,
                    reason: reason_view(entry.reason),
                    files: entry.file_count,
                    files_truncated: entry.file_count_truncated,
                })
                .collect(),
            refused: sync
                .refused
                .into_iter()
                .map(|change| EnvironmentWorkspaceRefusedView {
                    path: change.path,
                    message: change.message,
                })
                .collect(),
        },
        disconnecting,
        awaits_earlier_changes: sync.awaits_earlier_changes,
        created_at_ms: record.created_at_ms,
        updated_at_ms: record.updated_at_ms,
    }
}

fn reason_view(reason: LeftBehindReason) -> EnvironmentWorkspaceLeftBehindReason {
    use EnvironmentWorkspaceLeftBehindReason as View;
    match reason {
        LeftBehindReason::Generated => View::Generated,
        LeftBehindReason::Ignored => View::Ignored,
        LeftBehindReason::TooManyNew => View::TooManyNew,
        LeftBehindReason::TooLarge => View::TooLarge,
        LeftBehindReason::ChangesTooOften => View::ChangesTooOften,
        LeftBehindReason::NotAFile => View::NotAFile,
        LeftBehindReason::UnsupportedName => View::UnsupportedName,
        LeftBehindReason::Unreadable => View::Unreadable,
        LeftBehindReason::NotStorable => View::NotStorable,
        LeftBehindReason::Unknown => View::Other,
    }
}
