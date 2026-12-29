//! Files of a connected folder as they were in an earlier revision of its workspace.

use std::sync::Arc;

use async_trait::async_trait;
use environment_protocol::paths::EnvironmentPath;
use environments::EnvironmentId;
use harness::storage::BlobStore;
use tools::fs::{FileRevisions, FileSystem, FsError, FsPath, FsResult, VfsSnapshotFileSystem};
use vfs::{TreeEntry, VfsCatalogError, VfsError, VfsPath, VfsWorkspaceStore, lookup_tree_path};

use super::{gate::FolderGate, lookup::folder_at};

/// Only of the workspaces that are connected to one environment: the workspace follows
/// from the folder that the path is in, and nobody can name it.
pub(crate) struct ConnectedRevisions {
    pub(crate) gate: FolderGate,
    pub(crate) environment_id: EnvironmentId,
    pub(crate) workspaces: Arc<dyn VfsWorkspaceStore>,
    pub(crate) blobs: Arc<dyn BlobStore>,
}

#[async_trait]
impl FileRevisions for ConnectedRevisions {
    async fn open(&self, path: &FsPath, revision: u64) -> FsResult<(Arc<dyn FileSystem>, FsPath)> {
        let failed = |message: String| FsError::Failed { message };
        let connected = self
            .gate
            .store
            .list_connected_workspaces(&self.environment_id)
            .await
            .map_err(|error| failed(error.to_string()))?;
        let absolute = match path.environment_path() {
            Some(path) => Some(path.clone()),
            None => EnvironmentPath::new(path.as_str()).ok(),
        };
        let folder = absolute.and_then(|path| folder_at(&connected, &path, None));
        let Some((record, inside)) = folder else {
            return invalid(format!(
                "{path} is not in the folder of a connected workspace, so it has no revisions"
            ));
        };
        if inside.is_root() {
            return invalid(format!("{path} is a folder"));
        }
        let workspace_id = &record.workspace_id;
        let state = match self.workspaces.read_revision(workspace_id, revision).await {
            Ok(state) => state,
            Err(VfsCatalogError::NotFound { .. }) => {
                return invalid(format!(
                    "workspace {workspace_id} has no revision {revision}: there never was one, or it is so old that it was deleted"
                ));
            }
            Err(error) => return Err(failed(error.to_string())),
        };
        let inside = VfsPath::parse(format!("/{}", inside.as_str()))
            .map_err(|error| failed(error.to_string()))?;
        match lookup_tree_path(&*self.blobs, &state.snapshot_ref, &inside).await {
            Ok(TreeEntry::File(_)) => {}
            Ok(TreeEntry::Directory) => return invalid(format!("{path} is a folder")),
            Err(VfsError::NotFound { .. }) => {
                return invalid(format!("{path} does not exist in revision {revision}"));
            }
            Err(error) => return Err(failed(error.to_string())),
        }
        let source = FsPath::new(inside.as_str()).map_err(|error| failed(error.to_string()))?;
        let files = VfsSnapshotFileSystem::new(self.blobs.clone(), state.snapshot_ref);
        Ok((Arc::new(files), source))
    }
}

fn invalid<T>(message: String) -> FsResult<T> {
    Err(FsError::InvalidInput { message })
}
