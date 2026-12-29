//! What an agent can ask about the connected folders of a machine. All of it is what the
//! last syncs have recorded: nobody asks the machine, and none is woken for it.

use environment_protocol::{
    data::folder::{FolderAccess, FolderPath, LeftBehind, LeftBehindReason},
    paths::{EnvironmentPath, PathConvention, PathError, TreePath},
};
use environments::{
    EnvironmentId, EnvironmentRegistryError, EnvironmentWorkspaceRecord, ReplacedBecause,
    WorkspaceNotice, WorkspaceSyncStatus, folder_path_str, is_unexpected,
};
use harness::storage::BlobStore;
use tools::{
    environment::control::{
        ConnectedFolder, PathAnswer, ReplacedFile, UnsavedFiles, UnwrittenFile,
    },
    untrusted::{MAX_NAME_CHARS, unquoted},
};
use vfs::{TreeEntry, VfsError, VfsPath, lookup_tree_path};

use super::{
    gate::FolderGate,
    notices::{path_in, reason_text},
};

/// Most entries of one list, and of all lists together.
const MAX_LISTED: usize = 20;
const MAX_LISTED_IN_ALL: usize = 100;

/// Where relative paths start.
#[derive(Clone, Copy, Default)]
pub(crate) struct Directories<'a> {
    /// The session's own one.
    pub(crate) working: Option<&'a str>,
    /// The one of the machine, if somebody has seen it.
    pub(crate) default: Option<&'a str>,
}

impl FolderGate {
    /// The connected folders of a machine, and the answer for `path`.
    pub(crate) async fn describe(
        &self,
        blobs: &dyn BlobStore,
        environment_id: &EnvironmentId,
        path: Option<&str>,
        directories: Directories<'_>,
    ) -> Result<(Vec<ConnectedFolder>, Option<PathAnswer>), EnvironmentRegistryError> {
        let mut records = self.store.list_connected_workspaces(environment_id).await?;
        let (looked, notices) = if records.is_empty() {
            Default::default()
        } else {
            (
                self.look(environment_id, None).await?,
                self.store.list_notices(environment_id).await?,
            )
        };
        let answer = match path {
            Some(path) => {
                let (answer, workspace_id) =
                    answer(blobs, &records, &notices, path, directories).await;
                // What was asked for comes first, because the lists are limited.
                records.sort_by_key(|record| Some(&record.workspace_id) != workspace_id.as_ref());
                Some(answer)
            }
            None => None,
        };
        let default = default_of(directories, &records);
        let mut left = MAX_LISTED_IN_ALL;
        let folders = records.iter().map(|record| {
            let folder = looked.folders.iter().find(|folder| {
                folder.workspace_id == record.workspace_id && folder.connection == record.connection
            });
            let is_current = folder.is_none_or(|folder| folder.is_up_to_date());
            ConnectedFolder {
                path: listed_path(record, default.as_ref()),
                ..folder_view(record, is_current, &notices, &mut left)
            }
        });
        Ok((folders.collect(), answer))
    }
}

/// Whatever a machine or a person has named.
fn name(text: &str) -> String {
    unquoted(text, MAX_NAME_CHARS)
}

fn time(at_ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(at_ms)
        .unwrap_or_default()
        .format("%Y-%m-%d %H:%M:%S UTC")
        .to_string()
}

fn shown_path(record: &EnvironmentWorkspaceRecord) -> &str {
    let known = record.sync.folder_path.as_deref();
    known.unwrap_or_else(|| folder_path_str(&record.path))
}

/// Where a folder that no sync has found yet will be is only known with the root directory
/// of the machine.
fn listed_path(record: &EnvironmentWorkspaceRecord, default: Option<&EnvironmentPath>) -> String {
    if record.sync.folder_path.is_some() {
        return name(shown_path(record));
    }
    match absolute_folder(record, default) {
        Some(path) => name(path.as_str()),
        None => format!(
            "{}, below the root directory of the machine",
            name(shown_path(record))
        ),
    }
}

fn is_missing_here(entry: &LeftBehind) -> bool {
    entry.reason == LeftBehindReason::NotStorable
}

/// The first entries, as many as there is room for, and how many others there are.
fn listed<T, V>(
    entries: impl Iterator<Item = T>,
    left: &mut usize,
    view: impl Fn(T) -> V,
) -> (Vec<V>, usize) {
    let room = MAX_LISTED.min(*left);
    let mut entries = entries;
    let views: Vec<_> = entries.by_ref().take(room).map(view).collect();
    *left -= views.len();
    (views, entries.count())
}

fn folder_view(
    record: &EnvironmentWorkspaceRecord,
    is_current: bool,
    notices: &[WorkspaceNotice],
    left: &mut usize,
) -> ConnectedFolder {
    let sync = &record.sync;
    let folder = shown_path(record);
    let inside = |path: &str| name(&path_in(folder, path));
    let state = match sync.status {
        _ if sync.synced.is_none() => "not complete yet; nothing runs on this machine before it is",
        WorkspaceSyncStatus::UpToDate if is_current => "up to date",
        WorkspaceSyncStatus::UpToDate | WorkspaceSyncStatus::Syncing => "changes are on their way",
        WorkspaceSyncStatus::Waiting => "not up to date; it is tried again by itself",
        WorkspaceSyncStatus::Stopped => "not up to date; somebody has to change something first",
    };

    let mut unsaved: Vec<_> = sync
        .left_behind
        .iter()
        .filter(|entry| !is_missing_here(entry))
        .collect();
    unsaved.sort_by_key(|entry| (!is_unexpected(entry), !entry.unreported_change));
    let (only_on_this_machine, more_unsaved) = listed(unsaved.into_iter(), left, |entry| {
        let more = if entry.file_count_truncated {
            "more than "
        } else {
            ""
        };
        UnsavedFiles {
            path: inside(&entry.path),
            files: format!("{more}{}", entry.file_count),
            reason: reason_text(entry.reason).to_owned(),
        }
    });
    let refused = sync.refused.iter().map(|change| UnwrittenFile {
        path: inside(&change.path),
        reason: name(&change.message),
    });
    let not_storable = sync
        .left_behind
        .iter()
        .filter(|entry| is_missing_here(entry));
    let not_storable = not_storable.map(|entry| UnwrittenFile {
        path: inside(&entry.path),
        reason: reason_text(entry.reason).to_owned(),
    });
    let (not_written_here, more_unwritten) = listed(refused.chain(not_storable), left, |it| it);
    let notices: Vec<_> = notices
        .iter()
        .filter(|notice| notice.workspace_id == record.workspace_id)
        .collect();
    let files = notices.iter().flat_map(|notice| {
        let files = notice.replaced.files.iter();
        files.map(|file| (notice.at_ms, file))
    });
    let (replaced, more_replaced) = listed(files, left, |(at_ms, file)| ReplacedFile {
        path: inside(&file.path),
        at: time(at_ms),
        reason: match file.because {
            ReplacedBecause::Changed => "somebody else changed it too, and their version counts",
            ReplacedBecause::Deleted => "somebody else deleted it while it was changed here",
            ReplacedBecause::ReadOnly => "the folder is read-only",
        }
        .to_owned(),
        revision: file.kept_revision,
    });
    let more_replaced = more_replaced
        + notices
            .iter()
            .map(|notice| notice.replaced.more)
            .sum::<usize>();
    let not_listed: Vec<_> = [
        (more_unsaved, "only on this machine"),
        (more_unwritten, "not written here"),
        (more_replaced, "replaced"),
    ]
    .into_iter()
    .filter(|(count, _)| *count > 0)
    .map(|(count, what)| format!("{count} more {what}"))
    .collect();

    ConnectedFolder {
        path: name(folder),
        workspace: record.workspace_id.to_string(),
        access: match record.access {
            FolderAccess::Read => "read-only",
            FolderAccess::Edit => "editable",
        }
        .to_owned(),
        state: state.to_owned(),
        reason: sync.message.as_deref().map(name),
        last_sync: sync.synced_at_ms.map(time),
        only_on_this_machine,
        not_written_here,
        replaced,
        not_listed: (!not_listed.is_empty()).then(|| not_listed.join(", ")),
    }
}

fn default_of(
    directories: Directories<'_>,
    records: &[EnvironmentWorkspaceRecord],
) -> Option<EnvironmentPath> {
    directories
        .default
        .and_then(|directory| absolute(directory).ok())
        .or_else(|| default_directory(records))
}

/// Where the daemon starts commands, as far as the connected folders tell.
fn default_directory(records: &[EnvironmentWorkspaceRecord]) -> Option<EnvironmentPath> {
    records.iter().find_map(|record| {
        let FolderPath::Relative { path } = &record.path else {
            return None;
        };
        let folder = record.sync.folder_path.as_deref()?;
        let directory = folder.strip_suffix(path.as_str())?;
        let shorter = directory.strip_suffix('/')?;
        // A root keeps its slash.
        EnvironmentPath::new(shorter)
            .or_else(|_| EnvironmentPath::new(directory))
            .ok()
    })
}

fn absolute(path: &str) -> Result<EnvironmentPath, PathError> {
    let convention = if path.starts_with('/') {
        PathConvention::Posix
    } else {
        PathConvention::Windows
    };
    environment_client::paths::absolute(path, convention)
}

/// `path` as an absolute one, or why there is none.
fn resolved(
    path: &str,
    working: Option<&str>,
    default: Option<&EnvironmentPath>,
) -> Result<EnvironmentPath, String> {
    let working = match (working, default) {
        (Some(working), Some(default)) => environment_client::paths::resolve(default, working).ok(),
        (Some(working), None) => absolute(working).ok(),
        (None, default) => default.cloned(),
    };
    match working {
        Some(working) => environment_client::paths::resolve(&working, path)
            .map_err(|_| "This is not a path on this machine.".to_owned()),
        None => absolute(path).map_err(|_| {
            "Where relative paths start on this machine is not known at the moment. Ask with an absolute path."
                .to_owned()
        }),
    }
}

/// The connected folder that `path` is in, and where in it. It goes by the names alone.
pub(super) fn folder_at<'a>(
    records: &'a [EnvironmentWorkspaceRecord],
    path: &EnvironmentPath,
    default: Option<&EnvironmentPath>,
) -> Option<(&'a EnvironmentWorkspaceRecord, TreePath)> {
    records
        .iter()
        .find_map(|record| Some((record, below(path, &absolute_folder(record, default)?)?)))
}

/// Where the folder is, or will be.
pub(crate) fn absolute_folder(
    record: &EnvironmentWorkspaceRecord,
    default: Option<&EnvironmentPath>,
) -> Option<EnvironmentPath> {
    match (&record.sync.folder_path, &record.path) {
        (Some(path), _) => EnvironmentPath::new(path.as_str()).ok(),
        (None, FolderPath::Absolute { path }) => Some(path.clone()),
        (None, FolderPath::Relative { path }) => default?.join(path).ok(),
    }
}

pub(crate) fn below(path: &EnvironmentPath, folder: &EnvironmentPath) -> Option<TreePath> {
    if path.convention() != folder.convention() {
        return None;
    }
    // Windows does not tell upper from lower case.
    let same = |left: &str, right: &str| match path.convention() {
        PathConvention::Posix => left == right,
        PathConvention::Windows => left.to_lowercase() == right.to_lowercase(),
    };
    let (drive, folder_drive) = (path.as_str().get(..2), folder.as_str().get(..2));
    if path.convention() == PathConvention::Windows && drive != folder_drive {
        return None;
    }
    let mut segments = path.segments();
    for part in folder.segments() {
        if !segments.next().is_some_and(|segment| same(segment, part)) {
            return None;
        }
    }
    let rest: Vec<_> = segments.collect();
    if rest.is_empty() {
        return Some(TreePath::root());
    }
    TreePath::new(rest.join("/")).ok()
}

async fn answer(
    blobs: &dyn BlobStore,
    records: &[EnvironmentWorkspaceRecord],
    notices: &[WorkspaceNotice],
    asked: &str,
    directories: Directories<'_>,
) -> (PathAnswer, Option<environments::VfsWorkspaceId>) {
    let default = default_of(directories, records);
    let path = match resolved(asked, directories.working, default.as_ref()) {
        Ok(path) => path,
        Err(answer) => {
            let answer = PathAnswer {
                path: name(asked),
                connected_folder: None,
                answer,
            };
            return (answer, None);
        }
    };
    let Some((record, inside)) = folder_at(records, &path, default.as_ref()) else {
        let contains = records.iter().any(|record| {
            let folder = absolute_folder(record, default.as_ref());
            folder.is_some_and(|folder| below(&folder, &path).is_some())
        });
        let mut answer =
            "Not in a connected folder: what is there exists only on this machine.".to_owned();
        if contains {
            answer.push_str(" The connected folders in it are the exception.");
        }
        if !records.is_empty() {
            answer.push_str(" Links are not followed.");
        }
        let answer = PathAnswer {
            path: name(path.as_str()),
            connected_folder: None,
            answer,
        };
        return (answer, None);
    };
    let common = in_workspace(blobs, record, &inside).await;
    let mut text = answer_inside(record, inside.as_str(), common);
    if let Some(at_ms) = last_replaced(record, notices, inside.as_str()) {
        text.push_str(&format!(
            " A version from this machine was replaced on {}, see replaced.",
            time(at_ms)
        ));
    }
    let answer = PathAnswer {
        path: name(path.as_str()),
        connected_folder: Some(name(shown_path(record))),
        answer: text,
    };
    (answer, Some(record.workspace_id.clone()))
}

/// When somebody else's version of the file at `path` last took the place of the one
/// on this machine.
fn last_replaced(
    record: &EnvironmentWorkspaceRecord,
    notices: &[WorkspaceNotice],
    path: &str,
) -> Option<i64> {
    notices
        .iter()
        .filter(|notice| notice.workspace_id == record.workspace_id)
        .filter(|notice| notice.replaced.files.iter().any(|file| file.path == path))
        .map(|notice| notice.at_ms)
        .max()
}

/// What both sides have there since the last sync.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Common {
    File,
    Folder,
    Nothing,
}

async fn in_workspace(
    blobs: &dyn BlobStore,
    record: &EnvironmentWorkspaceRecord,
    path: &TreePath,
) -> Common {
    if path.is_root() {
        return Common::Folder;
    }
    let Some(synced) = &record.sync.synced else {
        return Common::Nothing;
    };
    let Ok(path) = VfsPath::parse(format!("/{}", path.as_str())) else {
        return Common::Nothing;
    };
    match lookup_tree_path(blobs, &synced.snapshot_ref, &path).await {
        Ok(TreeEntry::File(_)) => Common::File,
        Ok(TreeEntry::Directory) => Common::Folder,
        Err(VfsError::NotFound { .. }) => Common::Nothing,
        Err(error) => {
            tracing::warn!(workspace_id = %record.workspace_id, %error, "could not look up a path in a connected workspace");
            Common::Nothing
        }
    }
}

/// `path` is `entry` or lies below it. Both are relative to the same folder.
fn is_in(path: &str, entry: &str) -> bool {
    entry == "."
        || path
            .strip_prefix(entry)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

fn answer_inside(record: &EnvironmentWorkspaceRecord, path: &str, common: Common) -> String {
    let sync = &record.sync;
    if sync.synced.is_none() {
        return "In a connected folder that is not complete yet. Nothing is saved before it is."
            .to_owned();
    }
    let holding = sync
        .left_behind
        .iter()
        .filter(|entry| is_in(path, &entry.path))
        .max_by_key(|entry| entry.path.len());
    let mut answer = match (record.access, holding, common) {
        (_, Some(entry), _) if is_missing_here(entry) => {
            "The workspace has it, but this machine cannot store it.".to_owned()
        }
        (FolderAccess::Read, _, Common::Nothing) => {
            "The folder is read-only: what exists only here is not saved, and stays as it is."
                .to_owned()
        }
        (FolderAccess::Read, _, _) => {
            "The folder is read-only: a change to a file of the workspace is undone and not saved."
                .to_owned()
        }
        (FolderAccess::Edit, Some(entry), Common::File) if entry.path == path => format!(
            "The workspace has an earlier version, and the one here is not saved: {}.",
            reason_text(entry.reason)
        ),
        (FolderAccess::Edit, Some(entry), Common::Folder) => format!(
            "The workspace has this folder, but new files in it are not saved: {}.",
            reason_text(entry.reason)
        ),
        (FolderAccess::Edit, Some(entry), Common::Nothing) => format!(
            "Not saved, it exists only on this machine: {}.",
            reason_text(entry.reason)
        ),
        (FolderAccess::Edit, _, Common::File) => {
            "Saved in the workspace, and so is every change.".to_owned()
        }
        (FolderAccess::Edit, None, Common::Folder) => {
            "Saved in the workspace, and so is what changes in it.".to_owned()
        }
        (FolderAccess::Edit, None, Common::Nothing) => {
            "The workspace does not have it yet. It is saved a moment after it is written, unless it is generated or an ignore file excludes it."
                .to_owned()
        }
    };
    let is_inside = |entry: &str| entry != path && is_in(entry, path);
    if record.access == FolderAccess::Edit
        && sync.left_behind.iter().any(|entry| is_inside(&entry.path))
    {
        answer.push_str(" Some of what is in it is not saved, see only_on_this_machine.");
    }
    if let Some(change) = sync.refused.iter().find(|change| is_in(path, &change.path)) {
        answer.push_str(&format!(
            " This machine could not write the version of the workspace: {}.",
            name(&change.message)
        ));
    } else if sync.status != WorkspaceSyncStatus::UpToDate {
        answer.push_str(" The folder is not up to date at the moment.");
    }
    answer
}
