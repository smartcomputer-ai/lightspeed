//! Workspaces that are connected to an environment: folders on the machine that
//! Lightspeed keeps the same as the workspace.
//!
//! A connection belongs to the machine, like its variables. It has a number that
//! no other connection ever has, so nothing that belongs to an earlier one can
//! write any more. Within a connection, each sync gets a higher `epoch`, and only
//! the latest one may record what it did.

use std::{collections::BTreeSet, time::Duration};

use environment_protocol::{
    data::folder::{FolderAccess, FolderPath, LeftBehind, LeftBehindReason},
    paths::{EnvironmentPath, TreePath},
};
use harness::{BlobRef, SessionId};
use vfs::{CommitWorkspace, VfsCatalogError, VfsWorkspaceRecord};

use super::*;

/// Most workspaces of one environment. Daemons take no more folders.
pub const MAX_ENVIRONMENT_WORKSPACES: usize = 64;
/// Files of one workspace that is connected.
pub const MAX_WORKSPACE_FILES: u32 = 100_000;
/// Files and folders of one workspace that is connected. Daemons take no more.
pub const MAX_WORKSPACE_ENTRIES: u32 = 200_000;
pub const MAX_WORKSPACE_PATTERNS: usize = 200;
pub const MAX_WORKSPACE_PATTERN_BYTES: usize = 500;
/// How long it is known which files were replaced.
pub const WORKSPACE_NOTICE_RETENTION_MS: i64 = 24 * 60 * 60 * 1_000;
/// Refused changes that the state of a folder names.
pub const MAX_NAMED_REFUSALS: usize = 3;
/// Files that one notice names. The rest is a number.
pub const MAX_NOTICE_FILES: usize = 20;

/// From which size on new files on the machine are held back.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceLimits {
    /// New files below one folder.
    pub max_new_files: u32,
    /// New bytes below one folder.
    pub max_new_bytes: u64,
    /// One file.
    pub max_file_bytes: u64,
}

impl Default for WorkspaceLimits {
    fn default() -> Self {
        Self {
            max_new_files: 5_000,
            max_new_bytes: 2 * 1024 * 1024 * 1024,
            max_file_bytes: 1024 * 1024 * 1024,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum WorkspaceSyncStatus {
    /// A sync is under way, or about to start.
    Syncing,
    UpToDate,
    /// The machine sleeps, is away, or something failed that may work later.
    Waiting,
    /// Somebody has to change something first; the message says what.
    Stopped,
}

impl WorkspaceSyncStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Syncing => "syncing",
            Self::UpToDate => "upToDate",
            Self::Waiting => "waiting",
            Self::Stopped => "stopped",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        [Self::Syncing, Self::UpToDate, Self::Waiting, Self::Stopped]
            .into_iter()
            .find(|status| status.as_str() == value)
    }
}

/// What the last finished sync left.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkspaceSynced {
    /// The number the daemon knows this state of the folder by.
    pub state: u64,
    /// The revision of the workspace that the folder has.
    pub revision: u64,
    /// What both sides have in common.
    pub snapshot_ref: BlobRef,
}

/// A change that the machine did not make.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceRefusedChange {
    /// Relative to the folder.
    pub path: String,
    pub message: String,
}

/// How far the syncs of a connection are.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkspaceSyncState {
    pub status: WorkspaceSyncStatus,
    pub message: Option<String>,
    /// Since when it has this status.
    pub since_ms: i64,
    /// Since when syncs have failed; `None` while they work.
    pub outdated_since_ms: Option<i64>,
    /// The number of the latest sync that was started.
    pub epoch: u64,
    /// The daemon has taken the folder for this connection. From then on it is
    /// used as it is, also if the daemon has lost its memory.
    pub established: bool,
    /// Where the folder is, once the daemon has said it.
    pub folder_path: Option<String>,
    /// `None` until the folder was complete once, and again if the machine has a new
    /// folder that has to be filled.
    pub synced: Option<WorkspaceSynced>,
    /// When the last sync finished, also if the folder is a new one since.
    pub synced_at_ms: Option<i64>,
    /// What stays on the machine only.
    pub left_behind: Vec<LeftBehind>,
    /// What the machine could not take.
    pub refused: Vec<WorkspaceRefusedChange>,
    /// The folder was `edit` until now, so the machine may have changes that nobody has
    /// seen. Until the first complete sync as `read`, which keeps what it replaces.
    pub awaits_earlier_changes: bool,
    /// Counts the syncs that somebody asked for. A sync answers all requests
    /// that were made before it started.
    pub requested: u64,
    /// The latest request of somebody who needs everything saved, and not only a
    /// folder that can be used.
    pub save_requested: u64,
    /// The latest request after which everything that the machine had is saved, apart
    /// from new files that stay behind.
    pub completed: u64,
    /// The latest request that ended with a failure, or without everything saved.
    pub failed: u64,
    /// Since when somebody waits, while there is a request without an answer.
    pub requested_since_ms: i64,
    /// The revision of the workspace that could not be brought to the machine,
    /// although the machine was there. Trying it again at once would not help.
    pub failed_revision: Option<u64>,
    /// The machine was not there when it was last looked for.
    pub away: bool,
}

impl WorkspaceSyncState {
    /// The last sync did not finish, or the machine is away. A sync that only left
    /// something out has finished.
    pub fn has_failed(&self) -> bool {
        self.away || self.failed_revision.is_some()
    }

    /// Somebody asks for a sync. Returns the number of the request.
    pub(crate) fn request(&mut self, need: SyncNeed, at_ms: i64) -> u64 {
        if self.requested <= self.completed.max(self.failed) {
            self.requested_since_ms = at_ms;
        }
        self.requested += 1;
        if need == SyncNeed::Save {
            self.save_requested = self.requested;
        }
        self.requested
    }

    /// See [`may_lose_work`].
    pub(crate) fn may_lose_work(&self) -> bool {
        may_lose_work(&self.left_behind, &self.refused)
    }

    fn answer(&mut self, request: u64, all_saved: bool, at_ms: i64) {
        if request > self.completed.max(self.failed) {
            // Whoever is still waiting has asked since.
            self.requested_since_ms = at_ms;
        }
        let answered = if all_saved {
            &mut self.completed
        } else {
            &mut self.failed
        };
        *answered = request.max(*answered);
    }

    /// A connection that nothing has happened to yet.
    fn new(at_ms: i64) -> Self {
        Self {
            status: WorkspaceSyncStatus::Syncing,
            message: None,
            since_ms: at_ms,
            outdated_since_ms: None,
            epoch: 0,
            established: false,
            folder_path: None,
            synced: None,
            synced_at_ms: None,
            left_behind: Vec::new(),
            refused: Vec::new(),
            awaits_earlier_changes: false,
            requested: 1,
            save_requested: 0,
            completed: 0,
            failed: 0,
            requested_since_ms: at_ms,
            failed_revision: None,
            away: false,
        }
    }
}

/// Whether an agent should look at what a sync has left out: work that exists only on
/// the machine, or a file that is missing there. What programs generate, somebody has
/// excluded, or is saved a little later is none of that.
pub fn may_lose_work(left_behind: &[LeftBehind], refused: &[WorkspaceRefusedChange]) -> bool {
    !refused.is_empty() || left_behind.iter().any(is_unexpected)
}

/// See [`may_lose_work`].
pub fn is_unexpected(entry: &LeftBehind) -> bool {
    match entry.reason {
        LeftBehindReason::Generated
        | LeftBehindReason::Ignored
        | LeftBehindReason::ChangesTooOften => false,
        // A link has no contents. One that has taken the place of a file has.
        LeftBehindReason::NotAFile => entry.unreported_change,
        LeftBehindReason::TooManyNew
        | LeftBehindReason::TooLarge
        | LeftBehindReason::UnsupportedName
        | LeftBehindReason::Unreadable
        | LeftBehindReason::NotStorable
        | LeftBehindReason::Unknown => true,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnvironmentWorkspaceRecord {
    pub environment_id: EnvironmentId,
    pub workspace_id: VfsWorkspaceId,
    /// Unique among all connections there ever were.
    pub connection: u64,
    pub path: FolderPath,
    pub access: FolderAccess,
    pub description: Option<String>,
    /// In the syntax of a `.gitignore`.
    pub patterns: Vec<String>,
    pub limits: WorkspaceLimits,
    /// Caller metadata only.
    pub metadata: BTreeMap<String, String>,
    pub sync: WorkspaceSyncState,
    /// It ends after one more sync, if that succeeds before this time.
    pub disconnect_by_ms: Option<i64>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

impl EnvironmentWorkspaceRecord {
    pub fn key(&self) -> WorkspaceConnection {
        WorkspaceConnection {
            environment_id: self.environment_id.clone(),
            workspace_id: self.workspace_id.clone(),
            connection: self.connection,
        }
    }

    /// What is on the machine and nowhere else would be lost without another sync.
    pub fn needs_last_sync(&self) -> bool {
        self.access == FolderAccess::Edit && self.sync.synced_at_ms.is_some()
    }

    pub fn is_disconnecting(&self, now_ms: i64) -> bool {
        self.disconnect_by_ms.is_some_and(|by| by > now_ms)
    }

    /// Somebody waits until everything is saved.
    pub fn has_open_save(&self) -> bool {
        self.sync.save_requested > self.sync.completed.max(self.sync.failed)
    }

    /// Somebody waits for a sync, and none has answered yet.
    pub fn has_open_request(&self) -> bool {
        self.sync.requested > self.sync.completed.max(self.sync.failed)
    }

    /// Record a finished sync. False if another one has started since.
    pub fn finish(&mut self, request: &FinishWorkspaceSync) -> bool {
        if !self.is_current(request.connection, request.epoch) {
            return false;
        }
        let (status, message) = request.state();
        let sync = &mut self.sync;
        if sync.status != status {
            sync.status = status;
            sync.since_ms = request.at_ms;
        }
        sync.message = message;
        sync.outdated_since_ms = request
            .is_incomplete()
            .then(|| sync.outdated_since_ms.unwrap_or(request.at_ms));
        sync.established = true;
        sync.awaits_earlier_changes = false;
        sync.folder_path = Some(request.folder_path.clone());
        sync.synced = Some(request.synced.clone());
        sync.synced_at_ms = Some(request.at_ms);
        sync.left_behind = request.left_behind.clone();
        sync.refused = request.refused.clone();
        sync.answer(request.answers, request.all_saved, request.at_ms);
        sync.failed_revision = None;
        sync.away = false;
        true
    }

    /// Record a failed sync. False if another one has started since.
    pub fn fail(&mut self, request: &FailWorkspaceSync) -> bool {
        if !self.is_current(request.connection, request.epoch) {
            return false;
        }
        self.pause(request.status, &request.message, request.at_ms);
        self.sync.answer(request.answers, false, request.at_ms);
        self.sync.failed_revision = request.revision;
        self.sync.away = false;
        true
    }

    /// The machine cannot be reached or used.
    pub(crate) fn suspend(&mut self, status: WorkspaceSyncStatus, message: &str, at_ms: i64) {
        self.pause(status, message, at_ms);
        // A failure belongs to a machine that was there.
        self.sync.failed_revision = None;
        self.sync.away = true;
    }

    fn pause(&mut self, status: WorkspaceSyncStatus, message: &str, at_ms: i64) {
        let sync = &mut self.sync;
        if sync.status != status {
            sync.status = status;
            sync.since_ms = at_ms;
        }
        sync.message = clean_state_message(message);
        sync.outdated_since_ms.get_or_insert(at_ms);
    }

    /// The machine has a new folder, or knows nothing of it any more.
    pub(crate) fn forget_synced(&mut self, at_ms: i64) {
        self.advance(at_ms);
        let sync = &mut self.sync;
        sync.synced = None;
        sync.left_behind = Vec::new();
        sync.refused = Vec::new();
        sync.failed_revision = None;
    }

    /// A sync is under way and got further.
    pub(crate) fn advance(&mut self, at_ms: i64) {
        let sync = &mut self.sync;
        if sync.status != WorkspaceSyncStatus::Syncing {
            sync.status = WorkspaceSyncStatus::Syncing;
            sync.since_ms = at_ms;
            sync.message = None;
        }
    }

    pub(crate) fn is_current(&self, connection: u64, epoch: u64) -> bool {
        self.connection == connection && self.sync.epoch == epoch
    }
}

/// What a caller sets for one connection.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvironmentWorkspaceDraft {
    /// `None` keeps the path of an existing connection. A new one needs a path.
    pub path: Option<FolderPath>,
    pub access: FolderAccess,
    pub description: Option<String>,
    pub patterns: Vec<String>,
    pub limits: WorkspaceLimits,
    pub metadata: BTreeMap<String, String>,
}

impl EnvironmentWorkspaceDraft {
    fn validate(&self, workspace_id: &VfsWorkspaceId) -> Result<(), EnvironmentRegistryError> {
        validate_description(workspace_id.as_str(), self.description.as_deref())?;
        validate_caller_metadata(&self.metadata)
            .map_err(|error| invalid_error(format!("metadata of {workspace_id}: {error}")))?;
        if self.patterns.len() > MAX_WORKSPACE_PATTERNS {
            return invalid(format!(
                "the connection of {workspace_id} has more than {MAX_WORKSPACE_PATTERNS} patterns"
            ));
        }
        if self.patterns.iter().any(|pattern| {
            pattern.trim().is_empty()
                || pattern.len() > MAX_WORKSPACE_PATTERN_BYTES
                || pattern.chars().any(char::is_control)
        }) {
            return invalid(format!(
                "a pattern of {workspace_id} is one line of 1 to {MAX_WORKSPACE_PATTERN_BYTES} bytes"
            ));
        }
        let limits = &self.limits;
        let bytes = 1..=i64::MAX as u64;
        if !(1..=MAX_WORKSPACE_FILES).contains(&limits.max_new_files)
            || !bytes.contains(&limits.max_new_bytes)
            || !bytes.contains(&limits.max_file_bytes)
        {
            return invalid(format!(
                "the limits of {workspace_id} are positive, with at most {MAX_WORKSPACE_FILES} new files"
            ));
        }
        Ok(())
    }
}

/// Where a folder goes, as people write it: an absolute path, or one below the
/// directory that commands start in.
pub fn parse_folder_path(value: &str) -> Result<FolderPath, EnvironmentRegistryError> {
    let trimmed = value.trim();
    let parsed = if trimmed.starts_with('/') {
        EnvironmentPath::new(trimmed.trim_end_matches('/'))
            .ok()
            .filter(|path| !path.is_root())
            .map(|path| FolderPath::Absolute { path })
    } else {
        TreePath::new(trimmed.trim_start_matches("./").trim_end_matches('/'))
            .ok()
            .filter(|path| !path.is_root())
            .map(|path| FolderPath::Relative { path })
    };
    parsed.ok_or_else(|| {
        invalid_error(format!(
            "{value:?} is not a path for a folder: write an absolute path such as /srv/library or /C:/library, or one below the working directory such as library"
        ))
    })
}

pub fn folder_path_str(path: &FolderPath) -> &str {
    match path {
        FolderPath::Absolute { path } => path.as_str(),
        FolderPath::Relative { path } => path.as_str(),
    }
}

/// One is the other or lies below it, as far as their spelling says. The daemon
/// knows the rest.
fn paths_overlap(left: &FolderPath, right: &FolderPath) -> bool {
    if std::mem::discriminant(left) != std::mem::discriminant(right) {
        return false;
    }
    let parts = |path: &FolderPath| {
        folder_path_str(path)
            .split('/')
            .map(str::to_lowercase)
            .collect::<Vec<_>>()
    };
    let (left, right) = (parts(left), parts(right));
    left.iter().zip(&right).all(|(left, right)| left == right)
}

/// A path for a workspace whose caller named none: a folder with its name.
/// `taken` are the paths the environment has already.
pub fn default_folder_path(
    display_name: Option<&str>,
    workspace_id: &VfsWorkspaceId,
    taken: &[FolderPath],
) -> Result<FolderPath, EnvironmentRegistryError> {
    let name: String = display_name
        .unwrap_or_default()
        .chars()
        .map(|character| {
            if character.is_alphanumeric() || matches!(character, '.' | '_' | '-') {
                character
            } else {
                '-'
            }
        })
        .take(64)
        .collect();
    let name = name.trim_matches(['-', '.']);
    let own = parse_folder_path(workspace_id.as_str())?;
    if name.is_empty() {
        return Ok(own);
    }
    let named = parse_folder_path(name)?;
    Ok(if taken.iter().any(|path| paths_overlap(path, &named)) {
        own
    } else {
        named
    })
}

/// Connect workspaces to one environment, or change their connections: all or
/// none of them. Connections that are not named stay as they are.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PutEnvironmentWorkspaces {
    pub environment_id: EnvironmentId,
    pub workspaces: BTreeMap<VfsWorkspaceId, EnvironmentWorkspaceDraft>,
    /// Refuse a workspace that is connected already.
    pub create_only: bool,
    /// An `edit` connection that becomes `read` gets a new number, so nothing that
    /// the machine still sends for the old one counts.
    pub force: bool,
    pub at_ms: i64,
}

impl PutEnvironmentWorkspaces {
    /// The records to write, given everything the environment has. `numbers` are
    /// unused connection numbers, at least as many as there are workspaces.
    pub fn records(
        self,
        existing: &[EnvironmentWorkspaceRecord],
        numbers: &[u64],
    ) -> Result<Vec<EnvironmentWorkspaceRecord>, EnvironmentRegistryError> {
        validate_nonnegative_i64(self.at_ms, "at_ms")?;
        let mut numbers = numbers.iter();
        let mut paths: Vec<(VfsWorkspaceId, FolderPath)> = existing
            .iter()
            .map(|record| (record.workspace_id.clone(), record.path.clone()))
            .collect();
        let mut records = Vec::new();
        for (workspace_id, draft) in self.workspaces {
            draft.validate(&workspace_id)?;
            let previous = existing
                .iter()
                .find(|record| record.workspace_id == workspace_id);
            if let Some(previous) = previous {
                if self.create_only {
                    return Err(EnvironmentRegistryError::AlreadyExists {
                        kind: "environment_workspace",
                        id: format!("{}/{workspace_id}", self.environment_id),
                    });
                }
                let replaces = self.force
                    && previous.access == FolderAccess::Edit
                    && draft.access == FolderAccess::Read;
                if previous.is_disconnecting(self.at_ms) && !replaces {
                    return Err(EnvironmentRegistryError::Busy {
                        message: format!(
                            "workspace {workspace_id} is being disconnected; connect it again afterwards"
                        ),
                    });
                }
                let mut record = changed_connection(previous, draft, self.at_ms)?;
                if replaces {
                    record.connection = next_number(&mut numbers)?;
                    record.disconnect_by_ms = None;
                    // Nothing is known of the folder, except that it is ours.
                    record.sync = WorkspaceSyncState {
                        established: previous.sync.established,
                        awaits_earlier_changes: previous.sync.established,
                        folder_path: previous.sync.folder_path.clone(),
                        ..WorkspaceSyncState::new(self.at_ms)
                    };
                }
                records.push(record);
                continue;
            }
            let path = draft.path.ok_or_else(|| {
                invalid_error(format!("the connection of {workspace_id} needs a path"))
            })?;
            if let Some((other, _)) = paths.iter().find(|(_, taken)| paths_overlap(taken, &path)) {
                return invalid(format!(
                    "the folders of workspaces {other} and {workspace_id} overlap; choose another path"
                ));
            }
            paths.push((workspace_id.clone(), path.clone()));
            let connection = next_number(&mut numbers)?;
            records.push(EnvironmentWorkspaceRecord {
                environment_id: self.environment_id.clone(),
                workspace_id,
                connection,
                path,
                access: draft.access,
                description: draft.description,
                patterns: draft.patterns,
                limits: draft.limits,
                metadata: draft.metadata,
                sync: WorkspaceSyncState::new(self.at_ms),
                disconnect_by_ms: None,
                created_at_ms: self.at_ms,
                updated_at_ms: self.at_ms,
            });
        }
        if paths.len() > MAX_ENVIRONMENT_WORKSPACES {
            return invalid(format!(
                "an environment has at most {MAX_ENVIRONMENT_WORKSPACES} connected workspaces"
            ));
        }
        Ok(records)
    }
}

fn next_number<'a>(
    numbers: &mut impl Iterator<Item = &'a u64>,
) -> Result<u64, EnvironmentRegistryError> {
    numbers
        .next()
        .copied()
        .ok_or_else(|| EnvironmentRegistryError::Store {
            message: "there is no number for a new connection".to_owned(),
        })
}

fn changed_connection(
    previous: &EnvironmentWorkspaceRecord,
    draft: EnvironmentWorkspaceDraft,
    at_ms: i64,
) -> Result<EnvironmentWorkspaceRecord, EnvironmentRegistryError> {
    let workspace_id = &previous.workspace_id;
    if draft
        .path
        .as_ref()
        .is_some_and(|path| *path != previous.path)
    {
        return invalid(format!(
            "workspace {workspace_id} is connected at {}; disconnect it before you connect it somewhere else",
            folder_path_str(&previous.path)
        ));
    }
    let mut record = EnvironmentWorkspaceRecord {
        access: draft.access,
        description: draft.description,
        patterns: draft.patterns,
        limits: draft.limits,
        metadata: draft.metadata,
        updated_at_ms: previous.updated_at_ms.max(at_ms),
        ..previous.clone()
    };
    if record.access != previous.access
        || record.patterns != previous.patterns
        || record.limits != previous.limits
    {
        // The machine has to hear of it.
        record.sync.request(SyncNeed::Use, at_ms);
        record.sync.failed_revision = None;
    }
    if previous.access == FolderAccess::Edit && record.access == FolderAccess::Read {
        // A sync that is under way could still commit what the machine has changed.
        record.sync.epoch += 1;
        record.sync.awaits_earlier_changes = record.sync.established;
    } else if record.access == FolderAccess::Edit {
        record.sync.awaits_earlier_changes = false;
    }
    Ok(record)
}

impl EnvironmentRecord {
    /// Closing an environment ends its connections, and so does its failure.
    pub fn keeps_workspaces(&self) -> bool {
        matches!(
            self.state,
            EnvironmentState::Provisioning | EnvironmentState::Open
        )
    }
}

/// Refuse to connect a workspace to an environment that is going away.
pub fn require_connectable(
    environment: &EnvironmentRecord,
) -> Result<(), EnvironmentRegistryError> {
    if environment.keeps_workspaces() {
        return Ok(());
    }
    invalid(format!(
        "environment {} is {}",
        environment.environment_id,
        environment.state.as_str()
    ))
}

pub fn connection_not_found(connection: &WorkspaceConnection) -> EnvironmentRegistryError {
    not_found(
        "environment_workspace",
        &format!("{}/{}", connection.environment_id, connection.workspace_id),
    )
}

/// A connection, named so that a later one of the same workspace is not meant.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WorkspaceConnection {
    pub environment_id: EnvironmentId,
    pub workspace_id: VfsWorkspaceId,
    pub connection: u64,
}

/// A sync that finished.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FinishWorkspaceSync {
    pub environment_id: EnvironmentId,
    pub workspace_id: VfsWorkspaceId,
    pub connection: u64,
    pub epoch: u64,
    /// [`WorkspaceSyncState::requested`] when it started, or less if whoever waits
    /// has to wait for the next one.
    pub answers: u64,
    /// Everything that the machine had is saved, see [`WorkspaceSyncState::completed`].
    pub all_saved: bool,
    pub synced: WorkspaceSynced,
    pub folder_path: String,
    pub left_behind: Vec<LeftBehind>,
    pub refused: Vec<WorkspaceRefusedChange>,
    pub replaced: Vec<ReplacedWorkspaceFile>,
    pub at_ms: i64,
}

/// A sync that did not finish.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FailWorkspaceSync {
    pub environment_id: EnvironmentId,
    pub workspace_id: VfsWorkspaceId,
    pub connection: u64,
    pub epoch: u64,
    /// The requests that got their answer with this failure.
    pub answers: u64,
    /// `Waiting` or `Stopped`.
    pub status: WorkspaceSyncStatus,
    /// Shown to everybody who can read the environment, and to agents.
    pub message: String,
    /// See [`WorkspaceSyncState::failed_revision`].
    pub revision: Option<u64>,
    /// What it did before it failed.
    pub replaced: Vec<ReplacedWorkspaceFile>,
    pub at_ms: i64,
}

impl FinishWorkspaceSync {
    /// The machine misses something that the workspace has.
    pub fn is_incomplete(&self) -> bool {
        !self.refused.is_empty()
    }

    /// See [`may_lose_work`].
    pub fn may_lose_work(&self) -> bool {
        may_lose_work(&self.left_behind, &self.refused)
    }

    /// Status and message of the connection afterwards.
    pub fn state(&self) -> (WorkspaceSyncStatus, Option<String>) {
        if !self.is_incomplete() {
            return (WorkspaceSyncStatus::UpToDate, None);
        }
        let count = self.refused.len();
        let named: Vec<_> = self
            .refused
            .iter()
            .take(MAX_NAMED_REFUSALS)
            .map(|change| format!("{} ({})", change.path, change.message))
            .collect();
        let message = format!(
            "{count} {} could not be changed on the machine: {}{}",
            if count == 1 {
                "file or folder"
            } else {
                "files or folders"
            },
            named.join(", "),
            if count > named.len() { ", …" } else { "" }
        );
        (WorkspaceSyncStatus::Waiting, clean_state_message(&message))
    }

    pub fn key(&self) -> WorkspaceConnection {
        WorkspaceConnection {
            environment_id: self.environment_id.clone(),
            workspace_id: self.workspace_id.clone(),
            connection: self.connection,
        }
    }
}

impl FailWorkspaceSync {
    pub fn key(&self) -> WorkspaceConnection {
        WorkspaceConnection {
            environment_id: self.environment_id.clone(),
            workspace_id: self.workspace_id.clone(),
            connection: self.connection,
        }
    }
}

/// Why the machine's version of a file did not count.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ReplacedBecause {
    /// Somebody else changed it in the workspace at the same time.
    Changed,
    /// Somebody else deleted it.
    Deleted,
    /// The machine may not change the workspace.
    ReadOnly,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReplacedWorkspaceFile {
    /// Relative to the folder.
    pub path: String,
    pub because: ReplacedBecause,
    /// The revision of the workspace that has the machine's version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kept_revision: Option<u64>,
}

/// Files on a machine that one sync has replaced by the version of the workspace.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReplacedFiles {
    pub files: Vec<ReplacedWorkspaceFile>,
    /// How many more there were.
    #[serde(default)]
    pub more: usize,
}

impl ReplacedFiles {
    /// `None` if there are none.
    pub fn of(replaced: &[ReplacedWorkspaceFile]) -> Option<Self> {
        let files = &replaced[..replaced.len().min(MAX_NOTICE_FILES)];
        (!files.is_empty()).then(|| Self {
            files: files.to_vec(),
            more: replaced.len() - files.len(),
        })
    }
}

/// Something the agents on a machine have to hear once.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkspaceNotice {
    /// Grows with every notice.
    pub id: u64,
    pub workspace_id: VfsWorkspaceId,
    /// Where the folder is on the machine.
    pub folder_path: String,
    pub replaced: ReplacedFiles,
    pub at_ms: i64,
}

/// One connected folder, as whoever starts a command needs to know it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandFolder {
    pub workspace_id: VfsWorkspaceId,
    pub connection: u64,
    pub access: FolderAccess,
    /// Where it is, or is meant to be.
    pub path: String,
    pub status: WorkspaceSyncStatus,
    pub message: Option<String>,
    pub outdated_since_ms: Option<i64>,
    /// State and revision of the last finished sync.
    pub synced: Option<(u64, u64)>,
    /// The revision that the workspace has now.
    pub head_revision: u64,
    pub requested: u64,
    pub completed: u64,
    pub failed: u64,
    pub failed_revision: Option<u64>,
    pub away: bool,
    /// See [`may_lose_work`].
    pub may_lose_work: bool,
    /// How long somebody has been waiting, while there is a request without an answer.
    pub request_age: Option<Duration>,
}

impl CommandFolder {
    /// Somebody waits for a sync, and none has answered yet.
    pub fn has_open_request(&self) -> bool {
        self.requested > self.completed.max(self.failed)
    }

    /// See [`WorkspaceSyncState::has_failed`].
    pub fn has_failed(&self) -> bool {
        self.away || self.failed_revision.is_some()
    }

    pub fn is_up_to_date(&self) -> bool {
        self.synced
            .is_some_and(|(_, revision)| revision >= self.head_revision)
    }
}

/// The connected folders of an environment before a command.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CommandFolders {
    /// In the order of the workspace ids.
    pub folders: Vec<CommandFolder>,
    /// The latest notice of the environment, or zero.
    pub last_notice: u64,
    /// The latest notice that the session has heard; `None` if it has not used
    /// these folders before.
    pub heard_notice: Option<u64>,
    /// The session was told where it can look up what a sync has left out.
    pub told_where_to_look: bool,
}

/// What somebody who asks for a sync needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncNeed {
    /// The latest files in the folder. Files that change too often can wait.
    Use,
    /// Everything from the machine in the workspace.
    Save,
}

/// A universe's connected workspaces.
#[async_trait]
pub trait EnvironmentWorkspaceStore: Send + Sync {
    /// The environment must be `provisioning` or `open`, and the workspaces must
    /// exist. Returns what it wrote, in the order of the workspace ids.
    async fn put_connected_workspaces(
        &self,
        request: PutEnvironmentWorkspaces,
    ) -> Result<Vec<EnvironmentWorkspaceRecord>, EnvironmentRegistryError>;

    /// In the order of the workspace ids; empty for an environment that does not
    /// exist.
    async fn list_connected_workspaces(
        &self,
        environment_id: &EnvironmentId,
    ) -> Result<Vec<EnvironmentWorkspaceRecord>, EnvironmentRegistryError>;

    /// Every connection of one workspace, in the order of the environment ids; empty
    /// for a workspace that does not exist.
    async fn list_workspace_connections(
        &self,
        workspace_id: &VfsWorkspaceId,
    ) -> Result<Vec<EnvironmentWorkspaceRecord>, EnvironmentRegistryError>;

    /// Which of these connection numbers are in use, in any environment. A daemon can
    /// be attached to more than one.
    async fn connections_in_use(
        &self,
        connections: &[u64],
    ) -> Result<BTreeSet<u64>, EnvironmentRegistryError>;

    /// Ask for one more sync that saves everything, after which the connection ends.
    /// Returns the record, whose `requested` is the number of that sync. It lapses
    /// after `within`, because whoever asked may be gone by then. `None` takes it back.
    async fn set_disconnecting(
        &self,
        connection: &WorkspaceConnection,
        within: Option<Duration>,
    ) -> Result<EnvironmentWorkspaceRecord, EnvironmentRegistryError>;

    /// End a connection. With `only_if_disconnecting`, somebody has to have asked for
    /// it, and it has not lapsed or been taken back. False if nothing was removed.
    async fn remove_connected_workspace(
        &self,
        connection: &WorkspaceConnection,
        only_if_disconnecting: bool,
    ) -> Result<bool, EnvironmentRegistryError>;

    /// Everything that a command has to know, in one query.
    async fn read_command_folders(
        &self,
        environment_id: &EnvironmentId,
        session_id: Option<&SessionId>,
    ) -> Result<CommandFolders, EnvironmentRegistryError>;

    /// The notices after `heard`, up to `through`, and remember that the session
    /// has them. Without `heard`, it only remembers: a session is told what
    /// happens from its first command on. `told_where_to_look` is remembered as well.
    async fn hear_notices(
        &self,
        environment_id: &EnvironmentId,
        session_id: &SessionId,
        heard: Option<u64>,
        through: u64,
        told_where_to_look: bool,
    ) -> Result<Vec<WorkspaceNotice>, EnvironmentRegistryError>;

    /// All notices that are kept, the latest first, whoever has heard them.
    async fn list_notices(
        &self,
        environment_id: &EnvironmentId,
    ) -> Result<Vec<WorkspaceNotice>, EnvironmentRegistryError>;

    /// Ask for a sync that starts after now. Returns the number of each request;
    /// connections that have ended have none.
    async fn request_sync(
        &self,
        environment_id: &EnvironmentId,
        workspace_ids: &[VfsWorkspaceId],
        need: SyncNeed,
    ) -> Result<BTreeMap<VfsWorkspaceId, u64>, EnvironmentRegistryError>;

    /// Start a sync: gives it the next `epoch`. `None` if the connection has ended
    /// or `owner` does not hold the lease of the environment.
    async fn begin_sync(
        &self,
        connection: &WorkspaceConnection,
        owner: Uuid,
    ) -> Result<Option<EnvironmentWorkspaceRecord>, EnvironmentRegistryError>;

    /// The daemon has taken the folder. False if another sync has started since.
    async fn establish_folder(
        &self,
        connection: &WorkspaceConnection,
        epoch: u64,
        folder_path: &str,
    ) -> Result<bool, EnvironmentRegistryError>;

    /// The machine has a new folder, or knows nothing of it any more. It counts as never
    /// complete until a sync finishes. False if another sync has started since.
    async fn forget_synced(
        &self,
        connection: &WorkspaceConnection,
        epoch: u64,
        at_ms: i64,
    ) -> Result<bool, EnvironmentRegistryError>;

    /// The sync is still under way and got further. False if it may not go on,
    /// because another one has started or the connection has ended.
    async fn advance_sync(
        &self,
        connection: &WorkspaceConnection,
        epoch: u64,
        at_ms: i64,
    ) -> Result<bool, EnvironmentRegistryError>;

    /// Commit what a sync brings into the workspace. `None`, and nothing is written,
    /// if another sync has started since, the connection has ended, or `owner` does
    /// not hold the lease of the environment any more. Checked together with the
    /// commit: a process that was paused for longer than its lease would otherwise
    /// bring back what the machine has changed since.
    async fn commit_sync(
        &self,
        connection: &WorkspaceConnection,
        epoch: u64,
        owner: Uuid,
        commit: CommitWorkspace,
    ) -> Result<Option<VfsWorkspaceRecord>, VfsCatalogError>;

    /// False if another sync has started since, and nothing was recorded.
    async fn finish_sync(
        &self,
        request: FinishWorkspaceSync,
    ) -> Result<bool, EnvironmentRegistryError>;

    /// False if another sync has started since, and nothing was recorded.
    async fn fail_sync(&self, request: FailWorkspaceSync)
    -> Result<bool, EnvironmentRegistryError>;

    /// No folder of the environment can be synced, because the machine cannot be
    /// reached or used. With `answer_requests`, whoever waits is told so.
    async fn suspend_syncs(
        &self,
        environment_id: &EnvironmentId,
        owner: Uuid,
        status: WorkspaceSyncStatus,
        message: &str,
        answer_requests: bool,
        at_ms: i64,
    ) -> Result<(), EnvironmentRegistryError>;
}

#[cfg(test)]
mod tests;
