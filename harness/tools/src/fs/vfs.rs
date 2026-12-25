//! Filesystem adapters over CAS-backed VFS snapshots and workspaces.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

use async_trait::async_trait;
use harness::{
    BlobRef, ToolEffect,
    storage::{BlobGraphStore, BlobStore, BlobStoreError},
};

use crate::fs::{
    CreateDirectoryOptions, FileAccessPolicy, FileMetadata, FileSystem, FsError, FsPath, FsResult,
    FsVersion, ReadDirectoryEntry, RemoveOptions, RenameOptions, VersionedRead, WriteOptions,
};

/// Attempts at one head update before a busy workspace is reported as a conflict.
const HEAD_UPDATE_ATTEMPTS: usize = 8;

#[derive(Clone)]
pub struct VfsSnapshotFileSystem {
    blobs: Arc<dyn BlobStore>,
    snapshot_ref: BlobRef,
    manifest: Arc<::vfs::VfsSnapshotManifest>,
}

impl VfsSnapshotFileSystem {
    pub async fn new(
        blobs: Arc<dyn BlobStore>,
        snapshot_ref: BlobRef,
    ) -> Result<Self, ::vfs::VfsError> {
        let manifest = ::vfs::read_snapshot_manifest(blobs.as_ref(), &snapshot_ref).await?;
        Ok(Self::from_manifest(blobs, snapshot_ref, manifest))
    }

    pub fn from_manifest(
        blobs: Arc<dyn BlobStore>,
        snapshot_ref: BlobRef,
        manifest: ::vfs::VfsSnapshotManifest,
    ) -> Self {
        Self {
            blobs,
            snapshot_ref,
            manifest: Arc::new(manifest),
        }
    }

    pub fn snapshot_ref(&self) -> &BlobRef {
        &self.snapshot_ref
    }

    fn vfs_path(&self, path: &FsPath) -> FsResult<::vfs::VfsPath> {
        fs_path_to_vfs_path(path)
    }

    fn deny_write(&self, path: &FsPath) -> FsError {
        FsError::PermissionDenied { path: path.clone() }
    }
}

#[derive(Clone)]
pub struct VfsWorkspaceFileSystem {
    blobs: Arc<dyn BlobStore>,
    /// Records manifest-to-file edges on every head commit; absent for
    /// stores without a reachability catalog.
    blob_graph: Option<Arc<dyn BlobGraphStore>>,
    workspace_store: Arc<dyn ::vfs::VfsWorkspaceStore>,
    workspace_id: ::vfs::VfsWorkspaceId,
    effects: ToolEffectLog,
}

impl VfsWorkspaceFileSystem {
    pub fn new(
        blobs: Arc<dyn BlobStore>,
        workspace_store: Arc<dyn ::vfs::VfsWorkspaceStore>,
        workspace_id: ::vfs::VfsWorkspaceId,
    ) -> Self {
        Self {
            blobs,
            blob_graph: None,
            workspace_store,
            workspace_id,
            effects: ToolEffectLog::default(),
        }
    }

    pub fn with_blob_graph(mut self, blob_graph: Option<Arc<dyn BlobGraphStore>>) -> Self {
        self.blob_graph = blob_graph;
        self
    }

    fn with_effect_log(
        blobs: Arc<dyn BlobStore>,
        blob_graph: Option<Arc<dyn BlobGraphStore>>,
        workspace_store: Arc<dyn ::vfs::VfsWorkspaceStore>,
        workspace_id: ::vfs::VfsWorkspaceId,
        effects: ToolEffectLog,
    ) -> Self {
        Self {
            blobs,
            blob_graph,
            workspace_store,
            workspace_id,
            effects,
        }
    }

    pub fn workspace_id(&self) -> &::vfs::VfsWorkspaceId {
        &self.workspace_id
    }

    async fn read_head(&self) -> FsResult<(::vfs::VfsWorkspaceRecord, ::vfs::VfsSnapshotManifest)> {
        let record = self
            .workspace_store
            .read_workspace(&self.workspace_id)
            .await
            .map_err(map_vfs_catalog_error)?;
        let manifest =
            ::vfs::read_snapshot_manifest(self.blobs.as_ref(), &record.head_snapshot_ref)
                .await
                .map_err(|error| map_vfs_error(error, &FsPath::root()))?;
        Ok((record, manifest))
    }

    /// Publish `manifest` over `current`. `false` means another commit moved
    /// the head first and nothing was published.
    async fn commit_head(
        &self,
        current: ::vfs::VfsWorkspaceRecord,
        manifest: ::vfs::VfsSnapshotManifest,
    ) -> FsResult<bool> {
        let result = ::vfs::commit_snapshot_manifest(
            self.blobs.as_ref(),
            self.blob_graph.as_deref(),
            manifest,
        )
        .await
        .map_err(|error| map_vfs_error(error, &FsPath::root()))?;
        let updated = match self
            .workspace_store
            .compare_and_set_head(::vfs::CompareAndSetVfsWorkspaceHead {
                workspace_id: current.workspace_id,
                expected_revision: Some(current.revision),
                display_name: None,
                new_head_snapshot_ref: result.snapshot_ref,
                new_head_totals: result.manifest.totals,
                updated_at_ms: now_ms()?,
            })
            .await
        {
            Ok(updated) => updated,
            Err(::vfs::VfsCatalogError::RevisionConflict { .. }) => return Ok(false),
            Err(error) => return Err(map_vfs_catalog_error(error)),
        };
        self.effects.record(vfs_workspace_commit_effect(&updated));
        Ok(true)
    }

    /// Apply `update` to the head and publish the result. The head's
    /// compare-and-set covers the whole workspace, so a commit anywhere in the
    /// window re-runs `update` on the new head instead of failing it, and
    /// `update` judges its preconditions afresh each time.
    async fn update_head<F>(&self, request_path: &FsPath, update: F) -> FsResult<()>
    where
        F: Fn(&mut ::vfs::VfsSnapshotManifest) -> FsResult<()>,
    {
        for _ in 0..HEAD_UPDATE_ATTEMPTS {
            let (record, mut manifest) = self.read_head().await?;
            update(&mut manifest)?;
            if self.commit_head(record, manifest).await? {
                return Ok(());
            }
        }
        Err(FsError::Conflict {
            path: request_path.clone(),
        })
    }

    /// Put `file` at `path` exactly as it is: contents, mode and media type.
    async fn place_file(
        &self,
        path: &FsPath,
        file: &::vfs::VfsFile,
        options: RenameOptions,
    ) -> FsResult<()> {
        let vfs_path = fs_path_to_vfs_path(path)?;
        self.update_head(path, |manifest| {
            place_manifest_file(manifest, &vfs_path, path, file, options)
        })
        .await
    }
}

fn manifest_file<'a>(
    manifest: &'a ::vfs::VfsSnapshotManifest,
    path: &::vfs::VfsPath,
) -> Option<&'a ::vfs::VfsFile> {
    match ::vfs::lookup_snapshot_path(manifest, path) {
        Ok(::vfs::VfsNode::File(file)) => Some(file),
        _ => None,
    }
}

/// Write a file's new contents. An overwrite changes the contents and leaves the
/// mode alone; the caller decides the media type.
fn write_keeping_mode(
    manifest: &mut ::vfs::VfsSnapshotManifest,
    path: &::vfs::VfsPath,
    blob_ref: BlobRef,
    size_bytes: u64,
    media_type: Option<String>,
) -> Result<(), ::vfs::VfsError> {
    let executable = manifest_file(manifest, path).is_some_and(|file| file.executable);
    ::vfs::write_manifest_file_ref(manifest, path, blob_ref, size_bytes, media_type, executable)
}

fn place_manifest_file(
    manifest: &mut ::vfs::VfsSnapshotManifest,
    path: &::vfs::VfsPath,
    request_path: &FsPath,
    file: &::vfs::VfsFile,
    options: RenameOptions,
) -> FsResult<()> {
    if !options.overwrite && ::vfs::lookup_snapshot_path(manifest, path).is_ok() {
        return Err(FsError::AlreadyExists {
            path: request_path.clone(),
        });
    }
    ::vfs::write_manifest_file_ref(
        manifest,
        path,
        file.blob_ref.clone(),
        file.size_bytes,
        file.media_type.clone(),
        file.executable,
    )
    .map_err(|error| map_vfs_error(error, request_path))
}

fn only_files_move(path: &FsPath) -> FsError {
    FsError::Unsupported {
        message: format!("{path} is not a file; only files can be moved"),
    }
}

#[derive(Clone)]
pub struct AttachedVfsFileSystem {
    blobs: Arc<dyn BlobStore>,
    blob_graph: Option<Arc<dyn BlobGraphStore>>,
    workspace_store: Arc<dyn ::vfs::VfsWorkspaceStore>,
    attachments: Arc<Vec<::vfs::ResolvedWorkspaceAttachment>>,
    effects: ToolEffectLog,
}

#[derive(Clone, Debug)]
struct RoutedWorkspaceAttachment {
    attachment: ::vfs::ResolvedWorkspaceAttachment,
    inner_path: FsPath,
}

const VFS_WORKSPACE_COMMIT_EFFECT_KIND: &str = "lightspeed.vfs.workspace_commit.v1";

#[derive(Clone, Default)]
struct ToolEffectLog {
    effects: Arc<Mutex<Vec<ToolEffect>>>,
}

impl ToolEffectLog {
    fn record(&self, effect: ToolEffect) {
        self.effects
            .lock()
            .expect("tool effect log poisoned")
            .push(effect);
    }

    fn drain(&self) -> Vec<ToolEffect> {
        self.effects
            .lock()
            .expect("tool effect log poisoned")
            .drain(..)
            .collect()
    }
}

impl AttachedVfsFileSystem {
    pub fn new(
        blobs: Arc<dyn BlobStore>,
        workspace_store: Arc<dyn ::vfs::VfsWorkspaceStore>,
        mut attachments: Vec<::vfs::ResolvedWorkspaceAttachment>,
    ) -> FsResult<Self> {
        validate_attachments(&attachments)?;
        attachments.sort_by(|left, right| {
            right
                .path
                .depth()
                .cmp(&left.path.depth())
                .then_with(|| left.path.cmp(&right.path))
        });
        Ok(Self {
            blobs,
            blob_graph: None,
            workspace_store,
            attachments: Arc::new(attachments),
            effects: ToolEffectLog::default(),
        })
    }

    /// Record manifest-to-file edges on workspace commits made through this
    /// filesystem.
    pub fn with_blob_graph(mut self, blob_graph: Option<Arc<dyn BlobGraphStore>>) -> Self {
        self.blob_graph = blob_graph;
        self
    }

    pub fn attachments(&self) -> &[::vfs::ResolvedWorkspaceAttachment] {
        self.attachments.as_slice()
    }

    fn route_attachment(&self, path: &FsPath) -> FsResult<Option<RoutedWorkspaceAttachment>> {
        let vfs_path = fs_path_to_vfs_path(path)?;
        for attachment in self.attachments.iter() {
            if vfs_path_starts_with(&vfs_path, &attachment.path) {
                return Ok(Some(RoutedWorkspaceAttachment {
                    attachment: attachment.clone(),
                    inner_path: vfs_path_to_fs_path(&strip_attachment_path(
                        &vfs_path,
                        &attachment.path,
                    )?)?,
                }));
            }
        }
        Ok(None)
    }

    async fn file_system_for_attachment(
        &self,
        attachment: &::vfs::ResolvedWorkspaceAttachment,
        request_path: &FsPath,
    ) -> FsResult<Box<dyn FileSystem>> {
        match &attachment.target {
            ::vfs::ResolvedWorkspaceAttachmentTarget::AvailableSnapshot { snapshot_ref } => {
                let fs = VfsSnapshotFileSystem::new(self.blobs.clone(), snapshot_ref.clone())
                    .await
                    .map_err(|error| map_vfs_error(error, request_path))?;
                Ok(Box::new(fs))
            }
            ::vfs::ResolvedWorkspaceAttachmentTarget::AvailableWorkspace { workspace } => {
                Ok(Box::new(VfsWorkspaceFileSystem::with_effect_log(
                    self.blobs.clone(),
                    self.blob_graph.clone(),
                    self.workspace_store.clone(),
                    workspace.workspace_id.clone(),
                    self.effects.clone(),
                )))
            }
            ::vfs::ResolvedWorkspaceAttachmentTarget::Unavailable { reason, .. } => {
                Err(FsError::Unavailable {
                    path: request_path.clone(),
                    message: reason.clone(),
                })
            }
        }
    }

    fn writable_workspace_for_attachment(
        &self,
        attachment: &::vfs::ResolvedWorkspaceAttachment,
        request_path: &FsPath,
    ) -> FsResult<VfsWorkspaceFileSystem> {
        if !attachment.is_writable() {
            return Err(FsError::PermissionDenied {
                path: request_path.clone(),
            });
        }
        match &attachment.target {
            ::vfs::ResolvedWorkspaceAttachmentTarget::AvailableWorkspace { workspace } => {
                Ok(VfsWorkspaceFileSystem::with_effect_log(
                    self.blobs.clone(),
                    self.blob_graph.clone(),
                    self.workspace_store.clone(),
                    workspace.workspace_id.clone(),
                    self.effects.clone(),
                ))
            }
            ::vfs::ResolvedWorkspaceAttachmentTarget::AvailableSnapshot { .. } => {
                Err(FsError::PermissionDenied {
                    path: request_path.clone(),
                })
            }
            ::vfs::ResolvedWorkspaceAttachmentTarget::Unavailable { reason, .. } => {
                Err(FsError::Unavailable {
                    path: request_path.clone(),
                    message: reason.clone(),
                })
            }
        }
    }

    fn synthetic_directory_entries(&self, path: &FsPath) -> FsResult<Vec<ReadDirectoryEntry>> {
        let vfs_path = fs_path_to_vfs_path(path)?;
        let mut entries = BTreeMap::new();
        for attachment in self.attachments.iter() {
            if let Some(file_name) = immediate_attachment_child(&vfs_path, &attachment.path) {
                entries.insert(
                    file_name.to_owned(),
                    ReadDirectoryEntry {
                        file_name: file_name.to_owned(),
                        is_directory: true,
                        is_file: false,
                    },
                );
            }
        }
        Ok(entries.into_values().collect())
    }

    fn synthetic_metadata(&self, path: &FsPath) -> FsResult<Option<FileMetadata>> {
        if self.synthetic_directory_entries(path)?.is_empty() {
            return Ok(None);
        }
        Ok(Some(directory_metadata()))
    }
}

fn selected_entry(
    manifest: &::vfs::VfsSnapshotManifest,
    path: &FsPath,
) -> FsResult<::vfs::VfsEntry> {
    Ok(
        match ::vfs::lookup_snapshot_path(manifest, &fs_path_to_vfs_path(path)?)
            .map_err(|e| map_vfs_error(e, path))?
        {
            ::vfs::VfsNode::File(file) => ::vfs::VfsEntry::File(file.clone()),
            ::vfs::VfsNode::Directory(directory) => ::vfs::VfsEntry::Directory(directory.clone()),
        },
    )
}
struct WorkspaceCaptureTarget {
    filesystem: VfsWorkspaceFileSystem,
    current: ::vfs::VfsWorkspaceRecord,
    manifest: ::vfs::VfsSnapshotManifest,
    path: FsPath,
}
#[async_trait]
impl crate::fs::VfsCaptureTarget for WorkspaceCaptureTarget {
    fn blob_graph(&self) -> Option<Arc<dyn BlobGraphStore>> {
        self.filesystem.blob_graph.clone()
    }
    async fn commit(&self, entry: ::vfs::VfsEntry) -> FsResult<()> {
        let mut manifest = self.manifest.clone();
        ::vfs::replace_manifest_entry(&mut manifest, &fs_path_to_vfs_path(&self.path)?, entry)
            .map_err(|e| map_vfs_error(e, &self.path))?;
        // Capture keeps its one revision check: it never merges with a concurrent edit.
        if self
            .filesystem
            .commit_head(self.current.clone(), manifest)
            .await?
        {
            Ok(())
        } else {
            Err(FsError::Conflict {
                path: self.path.clone(),
            })
        }
    }
}

#[async_trait]
impl FileSystem for VfsSnapshotFileSystem {
    async fn write_file_ref(
        &self,
        path: &FsPath,
        _content: &crate::content::ContentDescriptor,
    ) -> FsResult<()> {
        Err(self.deny_write(path))
    }
    async fn export_vfs(&self, path: &FsPath) -> FsResult<::vfs::VfsEntry> {
        selected_entry(&self.manifest, path)
    }

    fn access_policy(&self) -> FileAccessPolicy {
        FileAccessPolicy::FullReadOnly
    }

    async fn read_file(&self, path: &FsPath) -> FsResult<Vec<u8>> {
        let vfs_path = self.vfs_path(path)?;
        ::vfs::read_snapshot_file(self.blobs.as_ref(), &self.manifest, &vfs_path)
            .await
            .map_err(|error| map_vfs_error(error, path))
    }

    async fn write_file(&self, path: &FsPath, _contents: Vec<u8>) -> FsResult<()> {
        Err(self.deny_write(path))
    }

    async fn create_directory(
        &self,
        path: &FsPath,
        _options: CreateDirectoryOptions,
    ) -> FsResult<()> {
        Err(self.deny_write(path))
    }

    async fn get_metadata(&self, path: &FsPath) -> FsResult<FileMetadata> {
        let vfs_path = self.vfs_path(path)?;
        let metadata = ::vfs::stat_snapshot_path(&self.manifest, &vfs_path)
            .map_err(|error| map_vfs_error(error, path))?;
        Ok(FileMetadata {
            is_directory: metadata.is_directory,
            is_file: metadata.is_file,
            is_symlink: false,
            created_at_ms: 0,
            modified_at_ms: 0,
        })
    }

    async fn read_directory(&self, path: &FsPath) -> FsResult<Vec<ReadDirectoryEntry>> {
        let vfs_path = self.vfs_path(path)?;
        ::vfs::list_snapshot_directory(&self.manifest, &vfs_path)
            .map(|entries| {
                entries
                    .into_iter()
                    .map(|entry| ReadDirectoryEntry {
                        file_name: entry.file_name,
                        is_directory: entry.is_directory,
                        is_file: entry.is_file,
                    })
                    .collect()
            })
            .map_err(|error| map_vfs_error(error, path))
    }

    async fn remove(&self, path: &FsPath, _options: RemoveOptions) -> FsResult<()> {
        Err(self.deny_write(path))
    }
}

#[async_trait]
impl FileSystem for VfsWorkspaceFileSystem {
    async fn write_file_ref(
        &self,
        path: &FsPath,
        content: &crate::content::ContentDescriptor,
    ) -> FsResult<()> {
        let vfs_path = fs_path_to_vfs_path(path)?;
        self.update_head(path, |manifest| {
            write_keeping_mode(
                manifest,
                &vfs_path,
                content.content_ref.clone(),
                content.byte_len,
                content.media_type.clone(),
            )
            .map_err(|error| map_vfs_error(error, path))
        })
        .await
    }
    async fn export_vfs(&self, path: &FsPath) -> FsResult<::vfs::VfsEntry> {
        let (_, manifest) = self.read_head().await?;
        selected_entry(&manifest, path)
    }
    async fn prepare_vfs_capture(
        &self,
        path: &FsPath,
        replace: bool,
    ) -> FsResult<Box<dyn crate::fs::VfsCaptureTarget>> {
        let (current, mut manifest) = self.read_head().await?;
        let vfs_path = fs_path_to_vfs_path(path)?;
        match ::vfs::lookup_snapshot_path(&manifest, &vfs_path) {
            Ok(_) if !replace => return Err(FsError::AlreadyExists { path: path.clone() }),
            Ok(_) | Err(::vfs::VfsError::NotFound { .. }) => (),
            Err(e) => return Err(map_vfs_error(e, path)),
        }
        if !vfs_path.components().is_empty() {
            let components = vfs_path.components();
            let parent =
                ::vfs::VfsPath::parse(format!("/{}", components[..components.len() - 1].join("/")))
                    .map_err(|e| map_vfs_error(e.into(), path))?;
            // Prepare parents in the private manifest; publish them together with
            // captured content under the original workspace revision check.
            ::vfs::create_manifest_directory(&mut manifest, &parent, true)
                .map_err(|e| map_vfs_error(e, path))?;
        }
        Ok(Box::new(WorkspaceCaptureTarget {
            filesystem: self.clone(),
            current,
            manifest,
            path: path.clone(),
        }))
    }

    fn access_policy(&self) -> FileAccessPolicy {
        FileAccessPolicy::FullReadWrite
    }

    async fn read_file(&self, path: &FsPath) -> FsResult<Vec<u8>> {
        let vfs_path = fs_path_to_vfs_path(path)?;
        let (_record, manifest) = self.read_head().await?;
        ::vfs::read_snapshot_file(self.blobs.as_ref(), &manifest, &vfs_path)
            .await
            .map_err(|error| map_vfs_error(error, path))
    }

    async fn read_file_versioned(&self, path: &FsPath) -> FsResult<VersionedRead> {
        let vfs_path = fs_path_to_vfs_path(path)?;
        let (_record, manifest) = self.read_head().await?;
        let bytes = ::vfs::read_snapshot_file(self.blobs.as_ref(), &manifest, &vfs_path)
            .await
            .map_err(|error| map_vfs_error(error, path))?;
        Ok(VersionedRead {
            bytes,
            version: manifest_file(&manifest, &vfs_path)
                .map(|file| FsVersion::new(file.blob_ref.as_str())),
        })
    }

    async fn write_file(&self, path: &FsPath, contents: Vec<u8>) -> FsResult<()> {
        self.write_file_with(path, contents, WriteOptions::default())
            .await
    }

    async fn write_file_with(
        &self,
        path: &FsPath,
        contents: Vec<u8>,
        options: WriteOptions,
    ) -> FsResult<()> {
        let vfs_path = fs_path_to_vfs_path(path)?;
        let size_bytes = contents.len() as u64;
        let blob_ref = self
            .blobs
            .put_bytes(contents)
            .await
            .map_err(|error| map_vfs_error(error.into(), path))?;
        self.update_head(path, |manifest| {
            if let Some(if_match) = &options.if_match
                && manifest_file(manifest, &vfs_path)
                    .is_none_or(|file| file.blob_ref.as_str() != if_match.as_str())
            {
                return Err(FsError::Conflict { path: path.clone() });
            }
            write_keeping_mode(manifest, &vfs_path, blob_ref.clone(), size_bytes, None)
                .map_err(|error| map_vfs_error(error, path))
        })
        .await
    }

    async fn create_directory(
        &self,
        path: &FsPath,
        options: CreateDirectoryOptions,
    ) -> FsResult<()> {
        let vfs_path = fs_path_to_vfs_path(path)?;
        self.update_head(path, |manifest| {
            ::vfs::create_manifest_directory(manifest, &vfs_path, options.recursive)
                .map_err(|error| map_vfs_error(error, path))
        })
        .await
    }

    async fn get_metadata(&self, path: &FsPath) -> FsResult<FileMetadata> {
        let vfs_path = fs_path_to_vfs_path(path)?;
        let (_record, manifest) = self.read_head().await?;
        let metadata = ::vfs::stat_snapshot_path(&manifest, &vfs_path)
            .map_err(|error| map_vfs_error(error, path))?;
        Ok(FileMetadata {
            is_directory: metadata.is_directory,
            is_file: metadata.is_file,
            is_symlink: false,
            created_at_ms: 0,
            modified_at_ms: 0,
        })
    }

    async fn read_directory(&self, path: &FsPath) -> FsResult<Vec<ReadDirectoryEntry>> {
        let vfs_path = fs_path_to_vfs_path(path)?;
        let (_record, manifest) = self.read_head().await?;
        ::vfs::list_snapshot_directory(&manifest, &vfs_path)
            .map(|entries| {
                entries
                    .into_iter()
                    .map(|entry| ReadDirectoryEntry {
                        file_name: entry.file_name,
                        is_directory: entry.is_directory,
                        is_file: entry.is_file,
                    })
                    .collect()
            })
            .map_err(|error| map_vfs_error(error, path))
    }

    async fn remove(&self, path: &FsPath, options: RemoveOptions) -> FsResult<()> {
        let vfs_path = fs_path_to_vfs_path(path)?;
        self.update_head(path, |manifest| {
            ::vfs::remove_manifest_path(manifest, &vfs_path, options.recursive, options.force)
                .map_err(|error| map_vfs_error(error, path))
        })
        .await
    }

    /// One commit: the source's entry moves unchanged, so its contents, mode and
    /// media type all arrive and no reader sees both or neither.
    async fn rename(
        &self,
        source_path: &FsPath,
        destination_path: &FsPath,
        options: RenameOptions,
    ) -> FsResult<()> {
        let source = fs_path_to_vfs_path(source_path)?;
        let destination = fs_path_to_vfs_path(destination_path)?;
        self.update_head(destination_path, |manifest| {
            let file = match ::vfs::lookup_snapshot_path(manifest, &source) {
                Ok(::vfs::VfsNode::File(file)) => file.clone(),
                Ok(::vfs::VfsNode::Directory(_)) => return Err(only_files_move(source_path)),
                Err(error) => return Err(map_vfs_error(error, source_path)),
            };
            place_manifest_file(manifest, &destination, destination_path, &file, options)?;
            if source != destination {
                ::vfs::remove_manifest_path(manifest, &source, false, false)
                    .map_err(|error| map_vfs_error(error, source_path))?;
            }
            Ok(())
        })
        .await
    }

    fn drain_tool_effects(&self) -> Vec<ToolEffect> {
        self.effects.drain()
    }
}

#[async_trait]
impl FileSystem for AttachedVfsFileSystem {
    async fn write_file_ref(
        &self,
        path: &FsPath,
        content: &crate::content::ContentDescriptor,
    ) -> FsResult<()> {
        let Some(resolved) = self.route_attachment(path)? else {
            return Err(FsError::PermissionDenied { path: path.clone() });
        };
        self.writable_workspace_for_attachment(&resolved.attachment, path)?
            .write_file_ref(&resolved.inner_path, content)
            .await
    }
    async fn export_vfs(&self, path: &FsPath) -> FsResult<::vfs::VfsEntry> {
        let route = self
            .route_attachment(path)?
            .ok_or_else(|| FsError::InvalidInput {
                message: "select one attached VFS workspace or snapshot".into(),
            })?;
        self.file_system_for_attachment(&route.attachment, path)
            .await?
            .export_vfs(&route.inner_path)
            .await
    }
    async fn prepare_vfs_capture(
        &self,
        path: &FsPath,
        replace: bool,
    ) -> FsResult<Box<dyn crate::fs::VfsCaptureTarget>> {
        let route = self
            .route_attachment(path)?
            .ok_or_else(|| FsError::InvalidInput {
                message: "select one attached VFS workspace".into(),
            })?;
        self.writable_workspace_for_attachment(&route.attachment, path)?
            .prepare_vfs_capture(&route.inner_path, replace)
            .await
    }

    fn access_policy(&self) -> FileAccessPolicy {
        if self
            .attachments
            .iter()
            .any(|attachment| attachment.is_writable())
        {
            FileAccessPolicy::FullReadWrite
        } else {
            FileAccessPolicy::FullReadOnly
        }
    }

    async fn read_file(&self, path: &FsPath) -> FsResult<Vec<u8>> {
        if let Some(resolved) = self.route_attachment(path)? {
            let fs = self
                .file_system_for_attachment(&resolved.attachment, path)
                .await?;
            return fs.read_file(&resolved.inner_path).await;
        }
        if self.synthetic_metadata(path)?.is_some() {
            return Err(FsError::InvalidInput {
                message: format!("path is not a file: {path}"),
            });
        }
        Err(FsError::NotFound { path: path.clone() })
    }

    async fn read_file_versioned(&self, path: &FsPath) -> FsResult<VersionedRead> {
        if let Some(resolved) = self.route_attachment(path)? {
            let fs = self
                .file_system_for_attachment(&resolved.attachment, path)
                .await?;
            return fs.read_file_versioned(&resolved.inner_path).await;
        }
        if self.synthetic_metadata(path)?.is_some() {
            return Err(FsError::InvalidInput {
                message: format!("path is not a file: {path}"),
            });
        }
        Err(FsError::NotFound { path: path.clone() })
    }

    async fn write_file(&self, path: &FsPath, contents: Vec<u8>) -> FsResult<()> {
        self.write_file_with(path, contents, WriteOptions::default())
            .await
    }

    async fn write_file_with(
        &self,
        path: &FsPath,
        contents: Vec<u8>,
        options: WriteOptions,
    ) -> FsResult<()> {
        let Some(resolved) = self.route_attachment(path)? else {
            return Err(FsError::PermissionDenied { path: path.clone() });
        };
        let fs = self.writable_workspace_for_attachment(&resolved.attachment, path)?;
        fs.write_file_with(&resolved.inner_path, contents, options)
            .await
    }

    async fn create_directory(
        &self,
        path: &FsPath,
        options: CreateDirectoryOptions,
    ) -> FsResult<()> {
        if let Some(resolved) = self.route_attachment(path)? {
            let fs = self.writable_workspace_for_attachment(&resolved.attachment, path)?;
            return fs.create_directory(&resolved.inner_path, options).await;
        }
        if self.synthetic_metadata(path)?.is_some() {
            return if options.recursive {
                Ok(())
            } else {
                Err(FsError::AlreadyExists { path: path.clone() })
            };
        }
        Err(FsError::PermissionDenied { path: path.clone() })
    }

    async fn get_metadata(&self, path: &FsPath) -> FsResult<FileMetadata> {
        if let Some(resolved) = self.route_attachment(path)? {
            let fs = self
                .file_system_for_attachment(&resolved.attachment, path)
                .await?;
            return fs.get_metadata(&resolved.inner_path).await;
        }
        if let Some(metadata) = self.synthetic_metadata(path)? {
            return Ok(metadata);
        }
        Err(FsError::NotFound { path: path.clone() })
    }

    async fn read_directory(&self, path: &FsPath) -> FsResult<Vec<ReadDirectoryEntry>> {
        if let Some(resolved) = self.route_attachment(path)? {
            let fs = self
                .file_system_for_attachment(&resolved.attachment, path)
                .await?;
            return fs.read_directory(&resolved.inner_path).await;
        }
        let entries = self.synthetic_directory_entries(path)?;
        if !entries.is_empty() {
            return Ok(entries);
        }
        Err(FsError::NotFound { path: path.clone() })
    }

    async fn remove(&self, path: &FsPath, options: RemoveOptions) -> FsResult<()> {
        let Some(resolved) = self.route_attachment(path)? else {
            return Err(FsError::PermissionDenied { path: path.clone() });
        };
        let fs = self.writable_workspace_for_attachment(&resolved.attachment, path)?;
        fs.remove(&resolved.inner_path, options).await
    }

    /// Within one workspace this is that workspace's single-commit move. Across
    /// workspaces it takes two commits, destination first, so a failure between
    /// them leaves both files and loses neither.
    async fn rename(
        &self,
        source_path: &FsPath,
        destination_path: &FsPath,
        options: RenameOptions,
    ) -> FsResult<()> {
        let Some(source) = self.route_attachment(source_path)? else {
            return Err(FsError::PermissionDenied {
                path: source_path.clone(),
            });
        };
        let Some(destination) = self.route_attachment(destination_path)? else {
            return Err(FsError::PermissionDenied {
                path: destination_path.clone(),
            });
        };
        let source_fs = self.writable_workspace_for_attachment(&source.attachment, source_path)?;
        let destination_fs =
            self.writable_workspace_for_attachment(&destination.attachment, destination_path)?;
        if source_fs.workspace_id == destination_fs.workspace_id {
            return source_fs
                .rename(&source.inner_path, &destination.inner_path, options)
                .await;
        }
        let ::vfs::VfsEntry::File(file) = source_fs.export_vfs(&source.inner_path).await? else {
            return Err(only_files_move(source_path));
        };
        destination_fs
            .place_file(&destination.inner_path, &file, options)
            .await?;
        source_fs
            .remove(&source.inner_path, RemoveOptions::file())
            .await
    }

    fn drain_tool_effects(&self) -> Vec<ToolEffect> {
        self.effects.drain()
    }
}

fn fs_path_to_vfs_path(path: &FsPath) -> FsResult<::vfs::VfsPath> {
    let path = fs_path_key(path)?;
    if path.is_root() {
        return Ok(::vfs::VfsPath::root());
    }
    ::vfs::VfsPath::parse(path.as_str()).map_err(|error| FsError::InvalidInput {
        message: error.to_string(),
    })
}

fn fs_path_key(path: &FsPath) -> FsResult<FsPath> {
    if path.has_unresolved_parent() {
        return Err(FsError::InvalidInput {
            message: format!("vfs path cannot contain unresolved parent components: {path}"),
        });
    }
    if path.is_absolute() {
        Ok(path.clone())
    } else if path.is_root() {
        Ok(FsPath::root())
    } else {
        FsPath::new(format!("/{}", path.as_str())).map_err(Into::into)
    }
}

fn vfs_path_to_fs_path(path: &::vfs::VfsPath) -> FsResult<FsPath> {
    FsPath::new(path.as_str()).map_err(Into::into)
}

fn strip_attachment_path(
    path: &::vfs::VfsPath,
    attachment_path: &::vfs::VfsPath,
) -> FsResult<::vfs::VfsPath> {
    if attachment_path.is_root() {
        return Ok(path.clone());
    }
    if path == attachment_path {
        return Ok(::vfs::VfsPath::root());
    }
    let suffix = path
        .as_str()
        .strip_prefix(attachment_path.as_str())
        .ok_or_else(|| FsError::InvalidInput {
            message: format!("path {path} is not under workspace attachment {attachment_path}"),
        })?;
    ::vfs::VfsPath::parse(suffix).map_err(|error| FsError::InvalidInput {
        message: error.to_string(),
    })
}

fn validate_attachments(attachments: &[::vfs::ResolvedWorkspaceAttachment]) -> FsResult<()> {
    let mut seen = BTreeSet::new();
    for attachment in attachments {
        if !seen.insert(attachment.path.clone()) {
            return Err(FsError::InvalidInput {
                message: format!("duplicate workspace attachment path: {}", attachment.path),
            });
        }
        if attachment.is_writable()
            && matches!(
                attachment.target,
                ::vfs::ResolvedWorkspaceAttachmentTarget::AvailableSnapshot { .. }
            )
        {
            return Err(FsError::InvalidInput {
                message: format!(
                    "snapshot workspace attachment cannot be writable: {}",
                    attachment.path
                ),
            });
        }
    }

    let attachments = attachments.iter().collect::<Vec<_>>();
    for (index, left) in attachments.iter().enumerate() {
        for right in attachments.iter().skip(index + 1) {
            if vfs_path_starts_with(&left.path, &right.path)
                || vfs_path_starts_with(&right.path, &left.path)
            {
                return Err(FsError::InvalidInput {
                    message: format!(
                        "nested workspace attachments are not supported: {} and {}",
                        left.path, right.path
                    ),
                });
            }
        }
    }
    Ok(())
}

fn immediate_attachment_child<'a>(
    parent: &::vfs::VfsPath,
    attachment_path: &'a ::vfs::VfsPath,
) -> Option<&'a str> {
    let parent_components = parent.components();
    let attachment_components = attachment_path.components();
    if parent_components.len() >= attachment_components.len() {
        return None;
    }
    if parent_components
        .iter()
        .zip(attachment_components.iter())
        .all(|(left, right)| left == right)
    {
        Some(attachment_components[parent_components.len()])
    } else {
        None
    }
}

fn vfs_path_starts_with(path: &::vfs::VfsPath, base: &::vfs::VfsPath) -> bool {
    if base.is_root() {
        return true;
    }
    path == base
        || path
            .as_str()
            .strip_prefix(base.as_str())
            .is_some_and(|suffix| suffix.starts_with('/'))
}

fn directory_metadata() -> FileMetadata {
    FileMetadata {
        is_directory: true,
        is_file: false,
        is_symlink: false,
        created_at_ms: 0,
        modified_at_ms: 0,
    }
}

fn now_ms() -> FsResult<i64> {
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| FsError::Failed {
            message: format!("system clock is before unix epoch: {error}"),
        })?
        .as_millis();
    i64::try_from(ms).map_err(|_| FsError::Failed {
        message: "current timestamp does not fit in i64 milliseconds".to_owned(),
    })
}

fn vfs_workspace_commit_effect(record: &::vfs::VfsWorkspaceRecord) -> ToolEffect {
    ToolEffect {
        kind: VFS_WORKSPACE_COMMIT_EFFECT_KIND.to_owned(),
        data: BTreeMap::from([
            (
                "workspace_id".to_owned(),
                record.workspace_id.as_str().to_owned(),
            ),
            ("revision".to_owned(), record.revision.to_string()),
        ]),
        refs: BTreeMap::from([("snapshot_ref".to_owned(), record.head_snapshot_ref.clone())]),
    }
}

fn map_vfs_error(error: ::vfs::VfsError, request_path: &FsPath) -> FsError {
    match error {
        ::vfs::VfsError::NotFound { .. } => FsError::NotFound {
            path: request_path.clone(),
        },
        ::vfs::VfsError::AlreadyExists { .. } => FsError::AlreadyExists {
            path: request_path.clone(),
        },
        ::vfs::VfsError::NotAFile { path } => FsError::InvalidInput {
            message: format!("path is not a file: {path}"),
        },
        ::vfs::VfsError::NotADirectory { path } => FsError::InvalidInput {
            message: format!("path is not a directory: {path}"),
        },
        ::vfs::VfsError::DirectoryNotEmpty { path } => FsError::InvalidInput {
            message: format!("directory is not empty: {path}"),
        },
        ::vfs::VfsError::InvalidOperation { message } => FsError::InvalidInput { message },
        ::vfs::VfsError::PathConflict { path, existing } => FsError::InvalidInput {
            message: format!("path conflicts with an existing {existing}: {path}"),
        },
        ::vfs::VfsError::BlobStore(BlobStoreError::NotFound { blob_ref }) => FsError::InvalidData {
            message: format!("vfs snapshot references missing blob: {blob_ref}"),
        },
        ::vfs::VfsError::BlobStore(error) => FsError::Failed {
            message: error.to_string(),
        },
        ::vfs::VfsError::InvalidPath(error) => FsError::InvalidInput {
            message: error.to_string(),
        },
        ::vfs::VfsError::InvalidManifest { message } => FsError::InvalidData { message },
        error => FsError::Failed {
            message: error.to_string(),
        },
    }
}

fn map_vfs_catalog_error(error: ::vfs::VfsCatalogError) -> FsError {
    match error {
        ::vfs::VfsCatalogError::AlreadyExists { id, .. } => FsError::AlreadyExists {
            path: FsPath::new(format!("/{}", id)).unwrap_or_else(|_| FsPath::root()),
        },
        ::vfs::VfsCatalogError::NotFound { id, .. } => FsError::NotFound {
            path: FsPath::new(format!("/{}", id)).unwrap_or_else(|_| FsPath::root()),
        },
        ::vfs::VfsCatalogError::RevisionConflict {
            workspace_id,
            expected_revision,
            actual_revision,
        } => FsError::Failed {
            message: format!(
                "vfs_workspace_revision_conflict: workspace {workspace_id}, expected revision {expected_revision}, actual revision {actual_revision}"
            ),
        },
        ::vfs::VfsCatalogError::InvalidInput { message } => FsError::InvalidInput { message },
        ::vfs::VfsCatalogError::Store { message } => FsError::Failed { message },
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use ::vfs::VfsWorkspaceStore;
    use async_trait::async_trait;
    use harness::{
        CoreAgentTools, RunId, SessionId, ToolBatchId, ToolCallId, ToolCallStatus, ToolId,
        ToolInvocationBatchRequest, ToolInvocationRequest, ToolName, TurnId,
        storage::{BlobStore, InMemoryBlobStore},
    };
    use tokio::sync::Mutex;

    use super::*;
    use crate::fs::FsToolContext;
    use crate::fs::tools::{
        ApplyPatchArgs, EditFileArgs, GlobArgs, GrepArgs, ListDirArgs, ReadFileArgs, WriteFileArgs,
        invoke_apply_patch, invoke_edit_file, invoke_glob, invoke_grep, invoke_list_dir,
        invoke_read_file, invoke_write_file,
    };
    use crate::runtime::InlineToolRuntime;
    use crate::runtime::ToolTarget;
    use crate::toolset::{ToolsetConfig, register_toolset};

    #[derive(Debug, Default)]
    struct TestWorkspaceStore {
        records: Mutex<BTreeMap<::vfs::VfsWorkspaceId, ::vfs::VfsWorkspaceRecord>>,
        forced_revision_conflicts: AtomicUsize,
        /// The head another writer publishes during the next forced conflict.
        rival_head: Mutex<Option<::vfs::VfsWorkspaceRecord>>,
    }

    impl TestWorkspaceStore {
        /// Answer the next `count` head updates with a revision conflict.
        fn with_forced_revision_conflicts(count: usize) -> Self {
            Self {
                forced_revision_conflicts: AtomicUsize::new(count),
                ..Self::default()
            }
        }
    }

    #[async_trait]
    impl ::vfs::VfsWorkspaceStore for TestWorkspaceStore {
        async fn create_workspace(
            &self,
            record: ::vfs::CreateVfsWorkspaceRecord,
        ) -> Result<::vfs::VfsWorkspaceRecord, ::vfs::VfsCatalogError> {
            let mut records = self.records.lock().await;
            if records.contains_key(&record.workspace_id) {
                return Err(::vfs::VfsCatalogError::AlreadyExists {
                    kind: "workspace",
                    id: record.workspace_id.to_string(),
                });
            }
            let record = ::vfs::VfsWorkspaceRecord {
                workspace_id: record.workspace_id,
                display_name: record.display_name,
                base_snapshot_ref: record.base_snapshot_ref,
                head_snapshot_ref: record.head_snapshot_ref,
                head_totals: record.head_totals,
                revision: 0,
                created_at_ms: record.created_at_ms,
                updated_at_ms: record.created_at_ms,
            };
            records.insert(record.workspace_id.clone(), record.clone());
            Ok(record)
        }

        async fn read_workspace(
            &self,
            workspace_id: &::vfs::VfsWorkspaceId,
        ) -> Result<::vfs::VfsWorkspaceRecord, ::vfs::VfsCatalogError> {
            self.records
                .lock()
                .await
                .get(workspace_id)
                .cloned()
                .ok_or_else(|| ::vfs::VfsCatalogError::NotFound {
                    kind: "workspace",
                    id: workspace_id.to_string(),
                })
        }

        async fn list_workspaces(
            &self,
        ) -> Result<Vec<::vfs::VfsWorkspaceRecord>, ::vfs::VfsCatalogError> {
            Ok(self.records.lock().await.values().cloned().collect())
        }

        async fn compare_and_set_head(
            &self,
            request: ::vfs::CompareAndSetVfsWorkspaceHead,
        ) -> Result<::vfs::VfsWorkspaceRecord, ::vfs::VfsCatalogError> {
            let mut records = self.records.lock().await;
            let record = records.get_mut(&request.workspace_id).ok_or_else(|| {
                ::vfs::VfsCatalogError::NotFound {
                    kind: "workspace",
                    id: request.workspace_id.to_string(),
                }
            })?;
            let revision_conflict = request
                .expected_revision
                .is_some_and(|expected_revision| record.revision != expected_revision);
            let forced = self
                .forced_revision_conflicts
                .load(Ordering::Relaxed)
                .checked_sub(1)
                .inspect(|left| {
                    self.forced_revision_conflicts
                        .store(*left, Ordering::Relaxed)
                })
                .is_some();
            if forced && let Some(rival) = self.rival_head.lock().await.take() {
                *record = rival;
            }
            if forced || revision_conflict {
                return Err(::vfs::VfsCatalogError::RevisionConflict {
                    workspace_id: request.workspace_id,
                    expected_revision: request.expected_revision.unwrap_or(record.revision),
                    actual_revision: record.revision + u64::from(forced),
                });
            }
            if let Some(display_name) = request.display_name {
                record.display_name = Some(display_name);
            }
            record.head_snapshot_ref = request.new_head_snapshot_ref;
            record.head_totals = request.new_head_totals;
            record.revision += 1;
            record.updated_at_ms = request.updated_at_ms;
            Ok(record.clone())
        }

        async fn delete_workspace(
            &self,
            workspace_id: &::vfs::VfsWorkspaceId,
        ) -> Result<::vfs::VfsWorkspaceRecord, ::vfs::VfsCatalogError> {
            self.records
                .lock()
                .await
                .remove(workspace_id)
                .ok_or_else(|| ::vfs::VfsCatalogError::NotFound {
                    kind: "workspace",
                    id: workspace_id.to_string(),
                })
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn capture_creates_missing_parents_only_with_successful_publication() {
        let store = Arc::new(TestWorkspaceStore::default());
        let (blobs, fs, _, _) = test_workspace_fs(
            store,
            vec![::vfs::InlineFile::new("sibling", b"keep".to_vec()).unwrap()],
        )
        .await;
        let entry = ::vfs::VfsEntry::File(::vfs::VfsFile {
            blob_ref: blobs.put_bytes(b"captured".to_vec()).await.unwrap(),
            size_bytes: 8,
            executable: true,
            media_type: None,
        });
        let selected = FsPath::new("/created/nested/file").unwrap();
        let parent = FsPath::new("/created").unwrap();
        let before = fs.read_head().await.unwrap().0;
        let target = fs.prepare_vfs_capture(&selected, false).await.unwrap();
        assert_eq!(fs.read_head().await.unwrap().0.revision, before.revision);
        assert!(matches!(
            fs.get_metadata(&parent).await,
            Err(FsError::NotFound { .. })
        ));
        fs.write_file(&FsPath::new("/sibling").unwrap(), b"concurrent".to_vec())
            .await
            .unwrap();
        assert!(target.commit(entry.clone()).await.is_err());
        assert!(matches!(
            fs.get_metadata(&parent).await,
            Err(FsError::NotFound { .. })
        ));

        let before = fs.read_head().await.unwrap().0;
        fs.prepare_vfs_capture(&selected, false)
            .await
            .unwrap()
            .commit(entry.clone())
            .await
            .unwrap();
        assert_eq!(
            fs.read_head().await.unwrap().0.revision,
            before.revision + 1
        );
        assert_eq!(fs.export_vfs(&selected).await.unwrap(), entry);
        assert_eq!(
            fs.read_file(&FsPath::new("/sibling").unwrap())
                .await
                .unwrap(),
            b"concurrent"
        );
        assert!(matches!(
            fs.prepare_vfs_capture(&selected, false).await,
            Err(FsError::AlreadyExists { .. })
        ));
        assert!(matches!(
            fs.prepare_vfs_capture(&FsPath::new("/sibling/missing/file").unwrap(), true)
                .await,
            Err(FsError::InvalidInput { .. })
        ));
        let read_only = crate::fs::read_only::ReadOnlyFileSystem::new(fs.clone());
        assert!(matches!(
            read_only
                .prepare_vfs_capture(&FsPath::new("/denied/missing/file").unwrap(), true)
                .await,
            Err(FsError::PermissionDenied { .. })
        ));
        assert!(matches!(
            fs.get_metadata(&FsPath::new("/denied").unwrap()).await,
            Err(FsError::NotFound { .. })
        ));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn capture_publication_replaces_boundary_and_rejects_concurrent_workspace_edits() {
        let store = Arc::new(TestWorkspaceStore::default());
        let (blobs, fs, _, _) = test_workspace_fs(
            store,
            vec![
                ::vfs::InlineFile::new("selected/old", b"old".to_vec()).unwrap(),
                ::vfs::InlineFile::new("sibling", b"keep".to_vec()).unwrap(),
            ],
        )
        .await;
        let blob = blobs.put_bytes(b"captured".to_vec()).await.unwrap();
        let entry = ::vfs::VfsEntry::File(::vfs::VfsFile {
            blob_ref: blob,
            size_bytes: 8,
            executable: true,
            media_type: None,
        });
        let selected = FsPath::new("/selected").unwrap();
        assert!(matches!(
            fs.prepare_vfs_capture(&selected, false).await,
            Err(FsError::AlreadyExists { .. })
        ));
        let target = fs.prepare_vfs_capture(&selected, true).await.unwrap();
        fs.write_file(&FsPath::new("/sibling").unwrap(), b"concurrent".to_vec())
            .await
            .unwrap();
        assert!(target.commit(entry.clone()).await.is_err());
        assert_eq!(
            fs.read_file(&FsPath::new("/selected/old").unwrap())
                .await
                .unwrap(),
            b"old"
        );
        fs.prepare_vfs_capture(&selected, true)
            .await
            .unwrap()
            .commit(entry.clone())
            .await
            .unwrap();
        assert_eq!(fs.export_vfs(&selected).await.unwrap(), entry);
        assert_eq!(
            fs.read_file(&FsPath::new("/sibling").unwrap())
                .await
                .unwrap(),
            b"concurrent"
        );
        let read_only = crate::fs::read_only::ReadOnlyFileSystem::new(fs.clone());
        assert!(matches!(
            read_only.prepare_vfs_capture(&selected, true).await,
            Err(FsError::PermissionDenied { .. })
        ));
        assert_eq!(read_only.export_vfs(&selected).await.unwrap(), entry);
        let root = fs.prepare_vfs_capture(&FsPath::root(), true).await.unwrap();
        assert!(
            root.commit(entry).await.is_err(),
            "a workspace root cannot become a file"
        );
    }

    async fn test_fs() -> VfsSnapshotFileSystem {
        let blobs = Arc::new(InMemoryBlobStore::new());
        let result = ::vfs::create_inline_snapshot(
            blobs.as_ref(),
            None,
            ::vfs::CreateInlineSnapshotRequest::new(vec![
                ::vfs::InlineFile::new("README.md", b"hello\n".to_vec()).unwrap(),
                ::vfs::InlineFile::new("src/lib.rs", b"pub fn f() {}\n".to_vec()).unwrap(),
            ]),
        )
        .await
        .expect("create snapshot");

        VfsSnapshotFileSystem::from_manifest(blobs, result.snapshot_ref, result.manifest)
    }

    #[tokio::test(flavor = "current_thread")]
    async fn content_reference_writes_reuse_binary_blobs_on_every_surface() {
        use crate::builtin::{
            BuiltinTool, BuiltinToolContext, BuiltinToolOperation as Op,
            BuiltinToolSurface as Surface,
        };
        struct NoContentRead {
            store: Arc<InMemoryBlobStore>,
            content: BlobRef,
        }
        #[async_trait]
        impl BlobStore for NoContentRead {
            async fn put_bytes(
                &self,
                bytes: Vec<u8>,
            ) -> Result<BlobRef, harness::storage::BlobStoreError> {
                self.store.put_bytes(bytes).await
            }
            async fn read_bytes(
                &self,
                reference: &BlobRef,
            ) -> Result<Vec<u8>, harness::storage::BlobStoreError> {
                assert_ne!(
                    reference, &self.content,
                    "reference writes must not load file bytes"
                );
                self.store.read_bytes(reference).await
            }
            async fn has_blob(
                &self,
                reference: &BlobRef,
            ) -> Result<bool, harness::storage::BlobStoreError> {
                self.store.has_blob(reference).await
            }
            async fn stat_blob(
                &self,
                reference: &BlobRef,
            ) -> Result<harness::storage::BlobInfo, harness::storage::BlobStoreError> {
                self.store.stat_blob(reference).await
            }
        }
        for surface in [
            Surface::Canonical,
            Surface::CodexLike,
            Surface::ClaudeCodeLike,
        ] {
            let (blobs, mut fs, _, _) =
                test_workspace_fs(Arc::new(TestWorkspaceStore::default()), Vec::new()).await;
            let bytes = vec![0, 255, 128, 1, 0];
            let reference = blobs.put_bytes(bytes.clone()).await.unwrap();
            let attachment = harness::FileAttachment::new(
                reference.clone(),
                "binary.dat".into(),
                Some("application/octet-stream".into()),
            );
            let store = Arc::new(NoContentRead {
                store: blobs.clone(),
                content: reference.clone(),
            });
            fs.blobs = store.clone();
            let ctx = FsToolContext::new(Arc::new(fs.clone()), store.clone())
                .with_content_resolver(
                    crate::content::ContentResolver::new(store)
                        .with_attachments(vec![harness::Attachment::File(attachment.clone())]),
                );
            let path_key = if surface == Surface::ClaudeCodeLike {
                "file_path"
            } else {
                "path"
            };
            let tool = BuiltinTool::vfs(Op::WriteFile, surface);
            let definition = tool
                .definition(
                    &ToolTarget::api_kind(harness::ProviderApiKind::OpenAiResponses),
                    false,
                )
                .unwrap();
            let validator = jsonschema::validator_for(&definition.input_schema).unwrap();
            for (index, input) in [
                serde_json::json!(reference),
                serde_json::json!(attachment.handle),
                serde_json::json!({"blobRef": reference, "mediaType":"application/octet-stream"}),
            ]
            .into_iter()
            .enumerate()
            {
                let destination = format!("/nested/{index}.dat");
                let arguments = serde_json::json!({path_key: destination, "content_ref":input});
                assert!(validator.is_valid(&arguments));
                let result = tool
                    .invoke_json(
                        BuiltinToolContext::Vfs {
                            filesystem: &ctx,
                            attachments: &[],
                        },
                        arguments,
                    )
                    .await
                    .unwrap();
                assert_eq!(result.output_json["bytes_written"], bytes.len());
                let vfs::VfsEntry::File(file) = fs
                    .export_vfs(&FsPath::new(destination).unwrap())
                    .await
                    .unwrap()
                else {
                    panic!("expected file")
                };
                assert_eq!(file.blob_ref, reference);
                assert_eq!(file.size_bytes, bytes.len() as u64);
            }
            for arguments in [
                serde_json::json!({path_key:"/invalid"}),
                serde_json::json!({path_key:"/invalid", "content":"text", "content_ref":reference}),
                serde_json::json!({path_key:"/invalid", "content":null, "content_ref":reference}),
                serde_json::json!({path_key:"/invalid", "content":"text", "content_ref":null}),
            ] {
                // Invocation enforces exclusivity even though the advertised
                // schema omits provider-incompatible top-level combinators.
                assert!(matches!(
                    tool.invoke_json(
                        BuiltinToolContext::Vfs {
                            filesystem: &ctx,
                            attachments: &[]
                        },
                        arguments
                    )
                    .await,
                    Err(crate::error::ToolError::InvalidRequest { .. })
                ));
            }
            let read_only = FsToolContext::new(
                Arc::new(crate::fs::ReadOnlyFileSystem::new(fs)),
                blobs.clone(),
            );
            assert!(matches!(
                tool.invoke_json(
                    BuiltinToolContext::Vfs {
                        filesystem: &read_only,
                        attachments: &[]
                    },
                    serde_json::json!({path_key:"/denied.dat", "content_ref":reference})
                )
                .await,
                Err(crate::error::ToolError::Filesystem(
                    FsError::PermissionDenied { .. }
                ))
            ));
            assert_eq!(blobs.read_bytes(&reference).await.unwrap(), bytes);
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn explicit_reference_preserves_versions_without_changing_other_tool_outputs() {
        use crate::builtin::{
            BuiltinTool, BuiltinToolContext, BuiltinToolOperation as Op,
            BuiltinToolSurface as Surface,
        };
        for surface in [
            Surface::Canonical,
            Surface::CodexLike,
            Surface::ClaudeCodeLike,
        ] {
            let store = Arc::new(TestWorkspaceStore::default());
            let (blobs, fs, _, _) = test_workspace_fs(
                store,
                vec![::vfs::InlineFile::new("report.md", b"original".to_vec()).unwrap()],
            )
            .await;
            let ctx = crate::fs::FsToolContext::new(Arc::new(fs), blobs.clone());
            let key = if surface == Surface::ClaudeCodeLike {
                "file_path"
            } else {
                "path"
            };
            let read = BuiltinTool::vfs(Op::ReadFile, surface)
                .invoke_json(
                    BuiltinToolContext::Vfs {
                        filesystem: &ctx,
                        attachments: &[],
                    },
                    serde_json::json!({key:"/report.md"}),
                )
                .await
                .unwrap();
            assert_eq!(read.model_visible_text, "     1 | original");
            assert!(read.attachments.is_empty());
            let reference = BuiltinTool::vfs(Op::Reference, surface)
                .invoke_json(
                    BuiltinToolContext::Vfs {
                        filesystem: &ctx,
                        attachments: &[],
                    },
                    serde_json::json!({"path":"/report.md"}),
                )
                .await
                .unwrap();
            assert_eq!(reference.attachments.len(), 1);
            assert_eq!(reference.output_json["byte_len"], 8);
            assert_eq!(
                reference.output_json["content_ref"],
                reference.attachments[0].content_ref().to_string()
            );
            assert!(reference.effects.is_empty());
            let write = BuiltinTool::vfs(Op::WriteFile, surface)
                .invoke_json(
                    BuiltinToolContext::Vfs {
                        filesystem: &ctx,
                        attachments: &[],
                    },
                    serde_json::json!({key:"/report.md", "content":"replacement"}),
                )
                .await
                .unwrap();
            assert_eq!(write.model_visible_text, "Wrote 11 bytes to /report.md");
            assert!(write.attachments.is_empty());
            let edit = BuiltinTool::vfs(Op::EditFile, surface).invoke_json(BuiltinToolContext::Vfs { filesystem: &ctx, attachments: &[] }, serde_json::json!({key:"/report.md", "old_string":"replacement", "new_string":"edited"})).await.unwrap();
            assert_eq!(
                edit.model_visible_text,
                "Replaced 1 match(es) in /report.md"
            );
            assert!(edit.attachments.is_empty());
            let after = BuiltinTool::vfs(Op::Reference, surface)
                .invoke_json(
                    BuiltinToolContext::Vfs {
                        filesystem: &ctx,
                        attachments: &[],
                    },
                    serde_json::json!({"path":"/report.md"}),
                )
                .await
                .unwrap();
            assert_ne!(
                after.attachments[0].handle(),
                reference.attachments[0].handle()
            );
            ctx.fs
                .remove(&FsPath::new("/report.md").unwrap(), RemoveOptions::file())
                .await
                .unwrap();
            assert_eq!(
                blobs
                    .read_bytes(reference.attachments[0].content_ref())
                    .await
                    .unwrap(),
                b"original"
            );
        }
    }

    async fn test_workspace_fs(
        store: Arc<TestWorkspaceStore>,
        files: Vec<::vfs::InlineFile>,
    ) -> (
        Arc<InMemoryBlobStore>,
        VfsWorkspaceFileSystem,
        ::vfs::VfsWorkspaceId,
        BlobRef,
    ) {
        let blobs = Arc::new(InMemoryBlobStore::new());
        let snapshot = ::vfs::create_inline_snapshot(
            blobs.as_ref(),
            None,
            ::vfs::CreateInlineSnapshotRequest::new(files),
        )
        .await
        .expect("create base snapshot");
        let workspace_id = ::vfs::VfsWorkspaceId::new("workspace_1");
        store
            .create_workspace(::vfs::CreateVfsWorkspaceRecord {
                workspace_id: workspace_id.clone(),
                display_name: None,
                base_snapshot_ref: Some(snapshot.snapshot_ref.clone()),
                head_snapshot_ref: snapshot.snapshot_ref.clone(),
                head_totals: snapshot.manifest.totals.clone(),
                created_at_ms: 1,
            })
            .await
            .expect("create workspace");
        let fs = VfsWorkspaceFileSystem::new(blobs.clone(), store, workspace_id.clone());
        (blobs, fs, workspace_id, snapshot.snapshot_ref)
    }

    async fn create_test_snapshot(
        blobs: &InMemoryBlobStore,
        files: Vec<::vfs::InlineFile>,
    ) -> ::vfs::CreateVfsSnapshotResult {
        ::vfs::create_inline_snapshot(blobs, None, ::vfs::CreateInlineSnapshotRequest::new(files))
            .await
            .expect("create snapshot")
    }

    async fn create_test_workspace(
        store: &TestWorkspaceStore,
        workspace_id: &str,
        snapshot_ref: BlobRef,
    ) -> ::vfs::VfsWorkspaceId {
        let workspace_id = ::vfs::VfsWorkspaceId::new(workspace_id);
        store
            .create_workspace(::vfs::CreateVfsWorkspaceRecord {
                workspace_id: workspace_id.clone(),
                display_name: None,
                base_snapshot_ref: Some(snapshot_ref.clone()),
                head_snapshot_ref: snapshot_ref,
                head_totals: ::vfs::VfsTotals::default(),
                created_at_ms: 1,
            })
            .await
            .expect("create workspace");
        workspace_id
    }

    fn resolved_attachment(
        path: &str,
        target: ::vfs::ResolvedWorkspaceAttachmentTarget,
        access: harness::WorkspaceAccess,
    ) -> ::vfs::ResolvedWorkspaceAttachment {
        ::vfs::ResolvedWorkspaceAttachment {
            path: ::vfs::VfsPath::parse(path).unwrap(),
            target,
            access,
        }
    }

    async fn test_attached_fs() -> (
        Arc<InMemoryBlobStore>,
        Arc<TestWorkspaceStore>,
        AttachedVfsFileSystem,
        ::vfs::VfsWorkspaceId,
    ) {
        let blobs = Arc::new(InMemoryBlobStore::new());
        let store = Arc::new(TestWorkspaceStore::default());

        let skill_snapshot = create_test_snapshot(
            blobs.as_ref(),
            vec![
                ::vfs::InlineFile::new("SKILL.md", b"# Rust Skill\n".to_vec()).unwrap(),
                ::vfs::InlineFile::new("references/info.md", b"reference\n".to_vec()).unwrap(),
            ],
        )
        .await;
        let workspace_snapshot = create_test_snapshot(blobs.as_ref(), Vec::new()).await;
        let workspace_id = create_test_workspace(
            store.as_ref(),
            "workspace_1",
            workspace_snapshot.snapshot_ref,
        )
        .await;
        let workspace = store
            .read_workspace(&workspace_id)
            .await
            .expect("workspace");
        let fs = AttachedVfsFileSystem::new(
            blobs.clone(),
            store.clone(),
            vec![
                resolved_attachment(
                    "/skills/rust",
                    ::vfs::ResolvedWorkspaceAttachmentTarget::AvailableSnapshot {
                        snapshot_ref: skill_snapshot.snapshot_ref,
                    },
                    harness::WorkspaceAccess::Read,
                ),
                resolved_attachment(
                    "/workspace",
                    ::vfs::ResolvedWorkspaceAttachmentTarget::AvailableWorkspace { workspace },
                    harness::WorkspaceAccess::Edit,
                ),
            ],
        )
        .expect("attached fs");

        (blobs, store, fs, workspace_id)
    }

    #[tokio::test(flavor = "current_thread")]
    async fn reference_preserves_workspace_origin_and_immutable_bytes() {
        use crate::runtime::{InlineToolRuntime, ToolBinding, ToolCatalog, ToolRuntime};
        let (blobs, _, fs, workspace_id) = test_attached_fs().await;
        let path = FsPath::new("/workspace/docs/report.md").unwrap();
        fs.create_directory(
            &FsPath::new("/workspace/docs").unwrap(),
            CreateDirectoryOptions { recursive: true },
        )
        .await
        .unwrap();
        fs.write_file(&path, b"original".to_vec()).await.unwrap();
        let mounts = fs.attachments().to_vec();
        let fs = Arc::new(fs);
        let ctx = crate::fs::FsToolContext::new(fs.clone(), blobs.clone())
            .with_cwd(FsPath::new("/workspace/docs").unwrap());
        let mut catalog = ToolCatalog::new();
        catalog.insert(ToolBinding::new(
            harness::ToolName::new("vfs_reference"),
            "vfs.reference",
        ));
        let runtime =
            InlineToolRuntime::with_vfs_filesystem(ctx, catalog).with_vfs_attachments(mounts);
        let result = runtime
            .invoke_json(
                &harness::ToolName::new("vfs_reference"),
                serde_json::json!({"path":"report.md"}),
            )
            .await
            .unwrap();
        let harness::Attachment::File(file) = &result.attachments[0] else {
            panic!("file attachment")
        };
        assert_eq!(
            file.source,
            Some(harness::AttachmentSource {
                kind: "vfs_workspace".into(),
                id: workspace_id.to_string(),
                path: "docs/report.md".into(),
            })
        );
        assert_eq!(result.output_json["source"]["id"], workspace_id.as_str());
        fs.write_file(&path, b"updated".to_vec()).await.unwrap();
        assert_eq!(
            blobs.read_bytes(&file.content_ref).await.unwrap(),
            b"original"
        );
        let snapshot = runtime
            .invoke_json(
                &harness::ToolName::new("vfs_reference"),
                serde_json::json!({"path":"/skills/rust/SKILL.md"}),
            )
            .await
            .unwrap();
        let harness::Attachment::File(file) = &snapshot.attachments[0] else {
            panic!("file attachment")
        };
        let source = file.source.as_ref().unwrap();
        assert_eq!(source.kind, "vfs_snapshot");
        assert_eq!(source.path, "SKILL.md");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn vfs_snapshot_file_system_reads_files() {
        let fs = test_fs().await;

        assert_eq!(
            fs.read_file_text(&FsPath::new("/README.md").unwrap())
                .await
                .expect("read absolute file"),
            "hello\n"
        );
        assert_eq!(
            fs.read_file_text(&FsPath::new("src/lib.rs").unwrap())
                .await
                .expect("read relative file"),
            "pub fn f() {}\n"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn vfs_snapshot_file_system_lists_directories() {
        let fs = test_fs().await;

        let root = fs.read_directory(&FsPath::root()).await.expect("list root");
        assert_eq!(
            root,
            vec![
                ReadDirectoryEntry {
                    file_name: "README.md".to_string(),
                    is_directory: false,
                    is_file: true,
                },
                ReadDirectoryEntry {
                    file_name: "src".to_string(),
                    is_directory: true,
                    is_file: false,
                },
            ]
        );

        let src = fs
            .read_directory(&FsPath::new("/src").unwrap())
            .await
            .expect("list src");
        assert_eq!(
            src,
            vec![ReadDirectoryEntry {
                file_name: "lib.rs".to_string(),
                is_directory: false,
                is_file: true,
            }]
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn vfs_snapshot_file_system_stats_paths() {
        let fs = test_fs().await;

        let root = fs.get_metadata(&FsPath::root()).await.expect("stat root");
        assert!(root.is_directory);
        assert!(!root.is_file);
        assert!(!root.is_symlink);
        assert_eq!(root.created_at_ms, 0);
        assert_eq!(root.modified_at_ms, 0);

        let file = fs
            .get_metadata(&FsPath::new("/README.md").unwrap())
            .await
            .expect("stat file");
        assert!(file.is_file);
        assert!(!file.is_directory);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn vfs_snapshot_file_system_rejects_writes() {
        let fs = test_fs().await;

        assert_eq!(fs.access_policy(), FileAccessPolicy::FullReadOnly);
        assert!(matches!(
            fs.write_file(&FsPath::new("/README.md").unwrap(), b"updated".to_vec())
                .await,
            Err(FsError::PermissionDenied { .. })
        ));
        assert!(matches!(
            fs.create_directory(
                &FsPath::new("/generated").unwrap(),
                CreateDirectoryOptions::recursive()
            )
            .await,
            Err(FsError::PermissionDenied { .. })
        ));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn vfs_snapshot_file_system_maps_missing_and_wrong_kind_errors() {
        let fs = test_fs().await;

        assert!(matches!(
            fs.read_file(&FsPath::new("/missing.txt").unwrap()).await,
            Err(FsError::NotFound { .. })
        ));
        assert!(matches!(
            fs.read_file(&FsPath::new("/src").unwrap()).await,
            Err(FsError::InvalidInput { .. })
        ));
        assert!(matches!(
            fs.read_directory(&FsPath::new("/README.md").unwrap()).await,
            Err(FsError::InvalidInput { .. })
        ));
        assert!(matches!(
            fs.read_file(&FsPath::new("../escape").unwrap()).await,
            Err(FsError::InvalidInput { .. })
        ));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn vfs_workspace_file_system_writes_new_snapshot_heads() {
        let store = Arc::new(TestWorkspaceStore::default());
        let (blobs, fs, workspace_id, base_snapshot_ref) = test_workspace_fs(
            store.clone(),
            vec![::vfs::InlineFile::new("README.md", b"base\n".to_vec()).unwrap()],
        )
        .await;

        assert_eq!(fs.access_policy(), FileAccessPolicy::FullReadWrite);
        fs.create_directory(
            &FsPath::new("/src").unwrap(),
            CreateDirectoryOptions::single(),
        )
        .await
        .expect("create src");
        fs.write_file(
            &FsPath::new("/src/lib.rs").unwrap(),
            b"pub fn f() {}\n".to_vec(),
        )
        .await
        .expect("write lib");

        assert_eq!(
            fs.read_file_text(&FsPath::new("/src/lib.rs").unwrap())
                .await
                .expect("read lib"),
            "pub fn f() {}\n"
        );
        let reloaded_fs =
            VfsWorkspaceFileSystem::new(blobs.clone(), store.clone(), workspace_id.clone());
        assert_eq!(
            reloaded_fs
                .read_file_text(&FsPath::new("/src/lib.rs").unwrap())
                .await
                .expect("read lib after reloading workspace head"),
            "pub fn f() {}\n"
        );
        let metadata = fs
            .get_metadata(&FsPath::new("/src/lib.rs").unwrap())
            .await
            .expect("stat lib");
        assert!(metadata.is_file);
        assert!(!metadata.is_symlink);

        let record = store
            .read_workspace(&workspace_id)
            .await
            .expect("read workspace");
        assert_eq!(record.revision, 2);
        assert_ne!(record.head_snapshot_ref, base_snapshot_ref);

        let base_manifest = ::vfs::read_snapshot_manifest(blobs.as_ref(), &base_snapshot_ref)
            .await
            .expect("read base manifest");
        assert!(matches!(
            ::vfs::lookup_snapshot_path(&base_manifest, &::vfs::VfsPath::parse("/src").unwrap()),
            Err(::vfs::VfsError::NotFound { .. })
        ));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn vfs_workspace_file_system_removes_and_renames_paths() {
        let store = Arc::new(TestWorkspaceStore::default());
        let (_blobs, fs, _workspace_id, _base_snapshot_ref) = test_workspace_fs(
            store,
            vec![::vfs::InlineFile::new("src/lib.rs", b"pub fn f() {}\n".to_vec()).unwrap()],
        )
        .await;

        fs.rename(
            &FsPath::new("/src/lib.rs").unwrap(),
            &FsPath::new("/src/moved.rs").unwrap(),
            RenameOptions::default(),
        )
        .await
        .expect("rename file");
        assert_eq!(
            fs.read_file_text(&FsPath::new("/src/moved.rs").unwrap())
                .await
                .expect("read moved file"),
            "pub fn f() {}\n"
        );
        assert!(matches!(
            fs.read_file(&FsPath::new("/src/lib.rs").unwrap()).await,
            Err(FsError::NotFound { .. })
        ));

        assert!(matches!(
            fs.remove(&FsPath::new("/src").unwrap(), RemoveOptions::file())
                .await,
            Err(FsError::InvalidInput { .. })
        ));
        fs.remove(&FsPath::new("/src").unwrap(), RemoveOptions::recursive())
            .await
            .expect("remove src");
        assert!(matches!(
            fs.read_directory(&FsPath::new("/src").unwrap()).await,
            Err(FsError::NotFound { .. })
        ));
        fs.remove(
            &FsPath::new("/missing").unwrap(),
            RemoveOptions::file().force(),
        )
        .await
        .expect("force remove missing");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_busy_workspace_retries_a_head_update_and_then_reports_a_conflict() {
        let store = Arc::new(TestWorkspaceStore::with_forced_revision_conflicts(
            HEAD_UPDATE_ATTEMPTS - 1,
        ));
        let (_blobs, fs, _workspace_id, _base_snapshot_ref) = test_workspace_fs(
            store.clone(),
            vec![::vfs::InlineFile::new("README.md", b"base\n".to_vec()).unwrap()],
        )
        .await;
        let readme = FsPath::new("/README.md").unwrap();

        fs.write_file(&readme, b"updated\n".to_vec())
            .await
            .expect("the last attempt lands");
        assert_eq!(fs.read_file_text(&readme).await.unwrap(), "updated\n");

        store
            .forced_revision_conflicts
            .store(HEAD_UPDATE_ATTEMPTS, Ordering::Relaxed);
        assert!(matches!(
            fs.write_file(&readme, b"never\n".to_vec()).await,
            Err(FsError::Conflict { path }) if path == readme
        ));
        assert_eq!(fs.read_file_text(&readme).await.unwrap(), "updated\n");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_versioned_write_conflicts_only_with_a_change_to_its_own_file() {
        let store = Arc::new(TestWorkspaceStore::default());
        let (blobs, fs, workspace_id, _) = test_workspace_fs(
            store.clone(),
            vec![
                ::vfs::InlineFile::new("notes.md", b"one\n".to_vec()).unwrap(),
                ::vfs::InlineFile::new("other.md", b"other\n".to_vec()).unwrap(),
            ],
        )
        .await;
        let other_session = VfsWorkspaceFileSystem::new(blobs, store, workspace_id);
        let notes = FsPath::new("/notes.md").unwrap();
        let other = FsPath::new("/other.md").unwrap();

        // A commit to another file moves the head but not this file's version.
        let read = fs.read_file_versioned(&notes).await.unwrap();
        let version = read.version.expect("a workspace file has a version");
        other_session
            .write_file(&other, b"elsewhere\n".to_vec())
            .await
            .unwrap();
        fs.write_file_with(
            &notes,
            b"mine\n".to_vec(),
            WriteOptions {
                if_match: Some(version.clone()),
            },
        )
        .await
        .expect("a commit to another file does not conflict");
        assert_eq!(fs.read_file_text(&other).await.unwrap(), "elsewhere\n");

        // The version read before that write no longer matches.
        assert!(matches!(
            other_session
                .write_file_with(
                    &notes,
                    b"lost\n".to_vec(),
                    WriteOptions {
                        if_match: Some(version.clone()),
                    },
                )
                .await,
            Err(FsError::Conflict { path }) if path == notes
        ));
        assert_eq!(fs.read_file_text(&notes).await.unwrap(), "mine\n");

        // Removing the file is a change to it as well.
        fs.remove(&notes, RemoveOptions::file()).await.unwrap();
        assert!(matches!(
            fs.write_file_with(
                &notes,
                b"lost\n".to_vec(),
                WriteOptions {
                    if_match: Some(version),
                },
            )
            .await,
            Err(FsError::Conflict { .. })
        ));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_versioned_write_rechecks_after_losing_the_head_race() {
        let store = Arc::new(TestWorkspaceStore::with_forced_revision_conflicts(1));
        let (_blobs, fs, _, _) = test_workspace_fs(
            store,
            vec![::vfs::InlineFile::new("notes.md", b"one\n".to_vec()).unwrap()],
        )
        .await;
        let notes = FsPath::new("/notes.md").unwrap();
        let read = fs.read_file_versioned(&notes).await.unwrap();
        fs.write_file_with(
            &notes,
            b"two\n".to_vec(),
            WriteOptions {
                if_match: read.version,
            },
        )
        .await
        .expect("the file did not change, so the retry lands");
        assert_eq!(fs.read_file_text(&notes).await.unwrap(), "two\n");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_file_changed_while_a_versioned_write_lost_the_head_race_is_a_conflict() {
        let store = Arc::new(TestWorkspaceStore::default());
        let (blobs, fs, workspace_id, _) = test_workspace_fs(
            store.clone(),
            vec![::vfs::InlineFile::new("notes.md", b"one\n".to_vec()).unwrap()],
        )
        .await;
        let notes = FsPath::new("/notes.md").unwrap();
        let read = fs.read_file_versioned(&notes).await.unwrap();

        // Make the other writer's commit, then rewind so it lands inside the window
        // between this write's first check and its compare-and-set.
        let before_rival = store.read_workspace(&workspace_id).await.unwrap();
        VfsWorkspaceFileSystem::new(blobs, store.clone(), workspace_id.clone())
            .write_file(&notes, b"theirs\n".to_vec())
            .await
            .unwrap();
        let rival = store.read_workspace(&workspace_id).await.unwrap();
        store
            .records
            .lock()
            .await
            .insert(workspace_id.clone(), before_rival);
        *store.rival_head.lock().await = Some(rival);
        store.forced_revision_conflicts.store(1, Ordering::Relaxed);

        assert!(matches!(
            fs.write_file_with(
                &notes,
                b"mine\n".to_vec(),
                WriteOptions {
                    if_match: read.version,
                },
            )
            .await,
            Err(FsError::Conflict { path }) if path == notes
        ));
        assert_eq!(fs.read_file_text(&notes).await.unwrap(), "theirs\n");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn edits_and_moves_keep_a_files_executable_flag() {
        let store = Arc::new(TestWorkspaceStore::default());
        let blobs = Arc::new(InMemoryBlobStore::new());
        let snapshot = ::vfs::create_inline_snapshot(
            blobs.as_ref(),
            None,
            ::vfs::CreateInlineSnapshotRequest::new(vec![
                ::vfs::InlineFile::new("run.sh", b"#!/bin/sh\necho one\n".to_vec())
                    .unwrap()
                    .executable(true),
                ::vfs::InlineFile::new("plain.txt", b"plain\n".to_vec()).unwrap(),
            ]),
        )
        .await
        .unwrap();
        let workspace_id = create_test_workspace(
            store.as_ref(),
            "workspace_executable",
            snapshot.snapshot_ref,
        )
        .await;
        let fs = VfsWorkspaceFileSystem::new(blobs.clone(), store, workspace_id);
        let ctx = FsToolContext::new(Arc::new(fs.clone()), blobs.clone());
        let executable = async |path: &str| {
            let ::vfs::VfsEntry::File(file) =
                fs.export_vfs(&FsPath::new(path).unwrap()).await.unwrap()
            else {
                panic!("expected a file at {path}");
            };
            file.executable
        };
        let script = FsPath::new("/run.sh").unwrap();

        invoke_edit_file(
            &ctx,
            EditFileArgs {
                path: script.clone().into(),
                old_string: "one".to_owned(),
                new_string: "two".to_owned(),
                replace_all: false,
            },
        )
        .await
        .unwrap();
        assert!(executable("/run.sh").await, "edit_file");

        fs.write_file(&script, b"#!/bin/sh\necho three\n".to_vec())
            .await
            .unwrap();
        assert!(executable("/run.sh").await, "write_file");

        let content_ref = blobs.put_bytes(b"#!/bin/sh\n".to_vec()).await.unwrap();
        fs.write_file_ref(
            &script,
            &crate::content::ContentDescriptor {
                content_ref,
                byte_len: 10,
                media_type: None,
                name: None,
                handle: None,
                source: None,
            },
        )
        .await
        .unwrap();
        assert!(executable("/run.sh").await, "write_file_ref");

        invoke_apply_patch(
            &ctx,
            ApplyPatchArgs {
                patch: "*** Begin Patch\n*** Update File: /run.sh\n@@\n #!/bin/sh\n+echo patched\n*** End Patch".to_owned(),
            },
        )
        .await
        .unwrap();
        assert!(executable("/run.sh").await, "apply_patch update");

        invoke_apply_patch(
            &ctx,
            ApplyPatchArgs {
                patch: "*** Begin Patch\n*** Update File: /run.sh\n*** Move to: /bin/run.sh\n@@\n #!/bin/sh\n+echo moved\n*** End Patch".to_owned(),
            },
        )
        .await
        .unwrap();
        assert!(executable("/bin/run.sh").await, "apply_patch move");

        // A move brings the source's flag, whatever the destination had.
        fs.rename(
            &FsPath::new("/plain.txt").unwrap(),
            &FsPath::new("/bin/run.sh").unwrap(),
            RenameOptions { overwrite: true },
        )
        .await
        .unwrap();
        assert!(!executable("/bin/run.sh").await, "rename over a script");

        // A new file starts plain.
        fs.write_file(&FsPath::new("/new.sh").unwrap(), b"new\n".to_vec())
            .await
            .unwrap();
        assert!(!executable("/new.sh").await, "new file");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_workspace_move_is_one_commit_and_refuses_what_it_cannot_do() {
        let store = Arc::new(TestWorkspaceStore::default());
        let (_blobs, fs, _, _) = test_workspace_fs(
            store,
            vec![
                ::vfs::InlineFile::new("a.txt", b"a\n".to_vec()).unwrap(),
                ::vfs::InlineFile::new("b.txt", b"b\n".to_vec()).unwrap(),
                ::vfs::InlineFile::new("dir/inner.txt", b"inner\n".to_vec()).unwrap(),
            ],
        )
        .await;
        let a = FsPath::new("/a.txt").unwrap();
        let b = FsPath::new("/b.txt").unwrap();
        let dir = FsPath::new("/dir").unwrap();
        let before = fs.read_head().await.unwrap().0.revision;

        assert!(matches!(
            fs.rename(&a, &b, RenameOptions::default()).await,
            Err(FsError::AlreadyExists { path }) if path == b
        ));
        assert!(matches!(
            fs.rename(&a, &dir, RenameOptions { overwrite: true }).await,
            Err(FsError::InvalidInput { .. })
        ));
        assert!(matches!(
            fs.rename(
                &dir,
                &FsPath::new("/moved").unwrap(),
                RenameOptions::default()
            )
            .await,
            Err(FsError::Unsupported { .. })
        ));
        assert!(matches!(
            fs.rename(
                &FsPath::new("/missing").unwrap(),
                &b,
                RenameOptions { overwrite: true }
            )
            .await,
            Err(FsError::NotFound { .. })
        ));
        assert_eq!(fs.read_head().await.unwrap().0.revision, before);

        fs.rename(&a, &a, RenameOptions { overwrite: true })
            .await
            .unwrap();
        assert_eq!(fs.read_file_text(&a).await.unwrap(), "a\n");

        let before = fs.read_head().await.unwrap().0.revision;
        fs.rename(&a, &b, RenameOptions { overwrite: true })
            .await
            .unwrap();
        assert_eq!(fs.read_head().await.unwrap().0.revision, before + 1);
        assert_eq!(fs.read_file_text(&b).await.unwrap(), "a\n");
        assert!(matches!(
            fs.read_file(&a).await,
            Err(FsError::NotFound { .. })
        ));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_move_between_attached_workspaces_keeps_the_flag() {
        let store = Arc::new(TestWorkspaceStore::default());
        let blobs = Arc::new(InMemoryBlobStore::new());
        let source = create_test_snapshot(
            blobs.as_ref(),
            vec![
                ::vfs::InlineFile::new("run.sh", b"#!/bin/sh\n".to_vec())
                    .unwrap()
                    .executable(true),
            ],
        )
        .await;
        let destination = create_test_snapshot(blobs.as_ref(), Vec::new()).await;
        let source_id =
            create_test_workspace(store.as_ref(), "workspace_source", source.snapshot_ref).await;
        let destination_id = create_test_workspace(
            store.as_ref(),
            "workspace_destination",
            destination.snapshot_ref,
        )
        .await;
        let attach = async |path: &str, id: &::vfs::VfsWorkspaceId| {
            resolved_attachment(
                path,
                ::vfs::ResolvedWorkspaceAttachmentTarget::AvailableWorkspace {
                    workspace: store.read_workspace(id).await.unwrap(),
                },
                harness::WorkspaceAccess::Edit,
            )
        };
        let fs = AttachedVfsFileSystem::new(
            blobs,
            store.clone(),
            vec![
                attach("/source", &source_id).await,
                attach("/destination", &destination_id).await,
            ],
        )
        .unwrap();
        let from = FsPath::new("/source/run.sh").unwrap();
        let to = FsPath::new("/destination/run.sh").unwrap();

        fs.rename(&from, &to, RenameOptions::default())
            .await
            .unwrap();

        let ::vfs::VfsEntry::File(file) = fs.export_vfs(&to).await.unwrap() else {
            panic!("expected a file");
        };
        assert!(file.executable);
        assert!(matches!(
            fs.read_file(&from).await,
            Err(FsError::NotFound { .. })
        ));

        // A versioned write through the attachment still honours its version.
        let read = fs.read_file_versioned(&to).await.unwrap();
        fs.write_file(&to, b"changed\n".to_vec()).await.unwrap();
        assert!(matches!(
            fs.write_file_with(
                &to,
                b"lost\n".to_vec(),
                WriteOptions {
                    if_match: read.version,
                },
            )
            .await,
            Err(FsError::Conflict { .. })
        ));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn vfs_workspace_file_system_records_commit_effects() {
        let store = Arc::new(TestWorkspaceStore::default());
        let (_blobs, fs, workspace_id, _base_snapshot_ref) =
            test_workspace_fs(store.clone(), Vec::new()).await;

        fs.write_file(&FsPath::new("/README.md").unwrap(), b"updated\n".to_vec())
            .await
            .expect("write file");

        let record = store
            .read_workspace(&workspace_id)
            .await
            .expect("read workspace");
        let effects = fs.drain_tool_effects();
        assert_eq!(effects.len(), 1);
        assert_eq!(effects[0].kind, VFS_WORKSPACE_COMMIT_EFFECT_KIND);
        assert_eq!(
            effects[0].data.get("workspace_id").map(String::as_str),
            Some(workspace_id.as_str())
        );
        assert_eq!(
            effects[0].refs.get("snapshot_ref"),
            Some(&record.head_snapshot_ref)
        );
        assert_eq!(
            effects[0].data.get("revision").map(String::as_str),
            Some("1")
        );
        assert!(fs.drain_tool_effects().is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn inline_runtime_surfaces_vfs_workspace_commit_effects() {
        let store = Arc::new(TestWorkspaceStore::default());
        let (blobs, fs, workspace_id, _base_snapshot_ref) =
            test_workspace_fs(store.clone(), Vec::new()).await;
        let ctx = FsToolContext::new(Arc::new(fs), blobs.clone());
        let target = ToolTarget::api_kind(harness::ProviderApiKind::OpenAiResponses);
        let toolset = register_toolset(&ToolsetConfig::workspace()).expect("toolset");
        let runtime =
            InlineToolRuntime::with_vfs_filesystem(ctx, crate::runtime::ToolCatalog::new());
        let args_ref = blobs
            .put_bytes(br#"{"path":"/README.md","content":"updated\n"}"#.to_vec())
            .await
            .expect("write args");

        let result = CoreAgentTools::invoke_batch(
            &runtime,
            ToolInvocationBatchRequest {
                vfs_working_directory: None,
                session_id: SessionId::new("session_1"),
                run_id: RunId::new(1),
                turn_id: TurnId::new(1),
                batch_id: ToolBatchId::new(1),
                promise_id_base: 1,
                active_environment_id: None,
                environment_policy: None,
                subagents_policy: None,
                code_mode_policy: None,
                workspace_attachments: Vec::new(),
                calls: vec![ToolInvocationRequest {
                    builtin: Some(harness::BuiltinToolCallRuntime {
                        spec: match &toolset.tools[&ToolId::new("vfs.write_file")].kind {
                            harness::ToolKind::Builtin(spec) => spec.clone(),
                            _ => panic!("built-in spec"),
                        },
                        model: harness::ModelSelection {
                            api_kind: target.api_kind,
                            provider_id: "test".into(),
                            model: "test".into(),
                        },
                    }),
                    call_id: ToolCallId::new("call_1"),
                    tool_id: Some(ToolId::new("vfs.write_file")),
                    tool_name: ToolName::new("vfs_write_file"),
                    arguments_ref: args_ref,
                    workflow_tool: None,
                    promise_control: None,
                    remote_mcp: None,
                }],
            },
        )
        .await
        .expect("invoke batch")
        .completed_result()
        .expect("completed batch")
        .single_result()
        .expect("single result");

        let record = store
            .read_workspace(&workspace_id)
            .await
            .expect("read workspace");
        assert_eq!(result.status, ToolCallStatus::Succeeded);
        assert_eq!(result.effects.len(), 1);
        assert_eq!(result.effects[0].kind, VFS_WORKSPACE_COMMIT_EFFECT_KIND);
        assert_eq!(
            result.effects[0]
                .data
                .get("workspace_id")
                .map(String::as_str),
            Some(workspace_id.as_str())
        );
        assert_eq!(
            result.effects[0].refs.get("snapshot_ref"),
            Some(&record.head_snapshot_ref)
        );
        assert_eq!(
            result.effects[0].data.get("revision").map(String::as_str),
            Some("1")
        );

        // A tool edit moves the head with no snapshot row, so the log holds the older
        // heads through this effect. The in-memory store's append runs the cross-check
        // that fails when a ref sits in a plain string.
        let completed = harness::CoreAgentEvent::Tool(harness::ToolEvent::CallCompleted {
            run_id: harness::RunId::new(1),
            turn_id: harness::TurnId::new(1),
            batch_id: harness::ToolBatchId::new(1),
            result: harness::ToolCallResult {
                call_id: result.call_id.clone(),
                status: result.status,
                output_ref: None,
                model_visible_context_entries: Vec::new(),
                error_ref: None,
                effects: result.effects.clone(),
                attachments: Vec::new(),
                duration_ms: None,
                output_bytes: None,
                truncated: false,
            },
        });
        let event = harness::CoreAgentCodec
            .encode_event(&completed)
            .expect("encode completion");
        assert!(
            harness::storage::event_blob_roots(&event)
                .expect("roots")
                .contains(&record.head_snapshot_ref)
        );
        let sessions = harness::storage::InMemorySessionStore::new();
        let session_id = harness::SessionId::new("vfs-commit");
        harness::storage::SessionStore::create_session(
            &sessions,
            harness::storage::CreateSession {
                metadata: Default::default(),
                session_id: session_id.clone(),
                display_name_source: None,
                display_name: None,
                origin: None,
                delete_after_close_ms: None,
                created_at_ms: 1,
            },
        )
        .await
        .expect("create session");
        harness::storage::SessionStore::append(
            &sessions,
            harness::storage::AppendSessionEvents {
                session_id,
                expected_head: None,
                events: vec![harness::storage::UncommittedStoredEvent {
                    observed_at_ms: 2,
                    joins: Default::default(),
                    event,
                }],
            },
        )
        .await
        .expect("the commit effect's ref is typed");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn existing_file_tools_work_against_vfs_workspace_file_system() {
        let store = Arc::new(TestWorkspaceStore::default());
        let (blobs, fs, _workspace_id, _base_snapshot_ref) =
            test_workspace_fs(store, Vec::new()).await;
        let fs_ctx = FsToolContext::new(Arc::new(fs.clone()), blobs)
            .with_cwd(FsPath::new("/workspace").unwrap());

        let write = invoke_write_file(
            &fs_ctx,
            WriteFileArgs {
                path: FsPath::new("src/lib.rs").unwrap().into(),
                content: Some("pub fn alpha() {}\n".to_owned()),
                content_ref: None,
            },
        )
        .await
        .expect("write through tool");
        assert_eq!(
            write.resolved_path,
            FsPath::new("/workspace/src/lib.rs").unwrap()
        );

        let read = invoke_read_file(
            &fs_ctx,
            ReadFileArgs {
                path: FsPath::new("src/lib.rs").unwrap().into(),
                offset: None,
                limit: None,
            },
        )
        .await
        .expect("read through tool");
        assert_eq!(read.text, "pub fn alpha() {}");

        invoke_edit_file(
            &fs_ctx,
            EditFileArgs {
                path: FsPath::new("src/lib.rs").unwrap().into(),
                old_string: "alpha".to_owned(),
                new_string: "beta".to_owned(),
                replace_all: false,
            },
        )
        .await
        .expect("edit through tool");

        invoke_apply_patch(
            &fs_ctx,
            ApplyPatchArgs {
                patch: "*** Begin Patch\n*** Add File: src/main.rs\n+fn main() {}\n*** End Patch"
                    .to_owned(),
            },
        )
        .await
        .expect("apply patch through tool");

        let grep = invoke_grep(
            &fs_ctx,
            GrepArgs {
                pattern: "beta".to_owned(),
                path: Some(FsPath::current_dir().into()),
                include: Some("*.rs".to_owned()),
                case_sensitive: true,
                max_depth: None,
                limit: None,
            },
        )
        .await
        .expect("grep through tool");
        assert_eq!(grep.matches.len(), 1);
        assert_eq!(
            grep.matches[0].path,
            FsPath::new("/workspace/src/lib.rs").unwrap()
        );

        let glob = invoke_glob(
            &fs_ctx,
            GlobArgs {
                pattern: "**/*.rs".to_owned(),
                path: Some(FsPath::current_dir().into()),
                max_depth: None,
                limit: None,
            },
        )
        .await
        .expect("glob through tool");
        assert_eq!(
            glob.matches,
            vec![
                FsPath::new("/workspace/src/lib.rs").unwrap(),
                FsPath::new("/workspace/src/main.rs").unwrap(),
            ]
        );

        let listing = invoke_list_dir(
            &fs_ctx,
            ListDirArgs {
                path: Some(FsPath::new("src").unwrap().into()),
            },
        )
        .await
        .expect("list through tool");
        assert_eq!(listing.entries.len(), 2);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn attached_vfs_file_system_lists_synthetic_directories_and_routes_attachments() {
        let (_blobs, _store, fs, workspace_id) = test_attached_fs().await;

        assert_eq!(fs.access_policy(), FileAccessPolicy::FullReadWrite);
        assert_eq!(
            fs.read_directory(&FsPath::root()).await.expect("list root"),
            vec![
                ReadDirectoryEntry {
                    file_name: "skills".to_owned(),
                    is_directory: true,
                    is_file: false,
                },
                ReadDirectoryEntry {
                    file_name: "workspace".to_owned(),
                    is_directory: true,
                    is_file: false,
                },
            ]
        );
        assert_eq!(
            fs.read_directory(&FsPath::new("/skills").unwrap())
                .await
                .expect("list synthetic skills"),
            vec![ReadDirectoryEntry {
                file_name: "rust".to_owned(),
                is_directory: true,
                is_file: false,
            }]
        );
        assert!(
            fs.get_metadata(&FsPath::new("/skills").unwrap())
                .await
                .expect("stat synthetic skills")
                .is_directory
        );
        assert_eq!(
            fs.read_file_text(&FsPath::new("/skills/rust/SKILL.md").unwrap())
                .await
                .expect("read skill"),
            "# Rust Skill\n"
        );

        assert!(matches!(
            fs.write_file(
                &FsPath::new("/skills/rust/SKILL.md").unwrap(),
                b"updated".to_vec()
            )
            .await,
            Err(FsError::PermissionDenied { .. })
        ));
        fs.write_file(
            &FsPath::new("/workspace/out.txt").unwrap(),
            b"out\n".to_vec(),
        )
        .await
        .expect("write workspace");
        assert_eq!(
            fs.read_file_text(&FsPath::new("/workspace/out.txt").unwrap())
                .await
                .expect("read workspace file"),
            "out\n"
        );

        let record = fs
            .workspace_store
            .read_workspace(&workspace_id)
            .await
            .expect("read workspace");
        assert_eq!(record.revision, 1);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn attached_vfs_file_system_rejects_invalid_attachment_tables() {
        let blobs = Arc::new(InMemoryBlobStore::new());
        let store = Arc::new(TestWorkspaceStore::default());
        let snapshot_ref = BlobRef::from_bytes(b"snapshot");
        let workspace = ::vfs::VfsWorkspaceRecord {
            workspace_id: ::vfs::VfsWorkspaceId::new("workspace_1"),
            display_name: None,
            base_snapshot_ref: None,
            head_snapshot_ref: snapshot_ref.clone(),
            head_totals: ::vfs::VfsTotals::default(),
            revision: 0,
            created_at_ms: 1,
            updated_at_ms: 1,
        };

        let duplicate = vec![
            resolved_attachment(
                "/workspace",
                ::vfs::ResolvedWorkspaceAttachmentTarget::AvailableWorkspace {
                    workspace: workspace.clone(),
                },
                harness::WorkspaceAccess::Edit,
            ),
            resolved_attachment(
                "/workspace",
                ::vfs::ResolvedWorkspaceAttachmentTarget::AvailableWorkspace { workspace },
                harness::WorkspaceAccess::Edit,
            ),
        ];
        assert!(matches!(
            AttachedVfsFileSystem::new(blobs.clone(), store.clone(), duplicate),
            Err(FsError::InvalidInput { .. })
        ));

        let nested = vec![
            resolved_attachment(
                "/skills",
                ::vfs::ResolvedWorkspaceAttachmentTarget::AvailableSnapshot {
                    snapshot_ref: snapshot_ref.clone(),
                },
                harness::WorkspaceAccess::Read,
            ),
            resolved_attachment(
                "/skills/rust",
                ::vfs::ResolvedWorkspaceAttachmentTarget::AvailableSnapshot {
                    snapshot_ref: snapshot_ref.clone(),
                },
                harness::WorkspaceAccess::Read,
            ),
        ];
        assert!(matches!(
            AttachedVfsFileSystem::new(blobs.clone(), store.clone(), nested),
            Err(FsError::InvalidInput { .. })
        ));

        let writable_snapshot = vec![resolved_attachment(
            "/skills/rust",
            ::vfs::ResolvedWorkspaceAttachmentTarget::AvailableSnapshot { snapshot_ref },
            harness::WorkspaceAccess::Edit,
        )];
        assert!(matches!(
            AttachedVfsFileSystem::new(blobs, store, writable_snapshot),
            Err(FsError::InvalidInput { .. })
        ));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn attached_vfs_file_system_renames_within_writable_attachments() {
        let (_blobs, _store, fs, _workspace_id) = test_attached_fs().await;

        fs.write_file(
            &FsPath::new("/workspace/draft.md").unwrap(),
            b"draft\n".to_vec(),
        )
        .await
        .expect("write draft");
        fs.rename(
            &FsPath::new("/workspace/draft.md").unwrap(),
            &FsPath::new("/workspace/final.md").unwrap(),
            RenameOptions::default(),
        )
        .await
        .expect("rename within the workspace");
        assert_eq!(
            fs.read_file_text(&FsPath::new("/workspace/final.md").unwrap())
                .await
                .expect("read renamed file"),
            "draft\n"
        );

        assert!(matches!(
            fs.rename(
                &FsPath::new("/workspace/final.md").unwrap(),
                &FsPath::new("/skills/rust/generated.md").unwrap(),
                RenameOptions::default(),
            )
            .await,
            Err(FsError::PermissionDenied { .. })
        ));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_patch_moving_into_a_read_only_attachment_reports_the_updated_source() {
        let (blobs, _store, fs, _workspace_id) = test_attached_fs().await;
        let source = FsPath::new("/workspace/draft.md").unwrap();
        fs.write_file(&source, b"draft\n".to_vec()).await.unwrap();
        let ctx = FsToolContext::new(Arc::new(fs.clone()), blobs);

        // Metadata cannot show a read-only target, so this one surfaces at commit.
        let error = invoke_apply_patch(
            &ctx,
            ApplyPatchArgs {
                patch: "*** Begin Patch\n*** Update File: /workspace/draft.md\n*** Move to: /skills/rust/draft.md\n@@\n-draft\n+final\n*** End Patch".to_owned(),
            },
        )
        .await
        .expect_err("the destination is read-only");

        let crate::error::ToolError::PatchPartiallyApplied {
            applied,
            failed_path,
            not_applied,
            source: cause,
        } = error
        else {
            panic!("expected a partial failure");
        };
        assert_eq!(applied.modified, vec![source.clone()]);
        assert_eq!(failed_path, FsPath::new("/skills/rust/draft.md").unwrap());
        assert_eq!(
            not_applied,
            vec!["move /workspace/draft.md to /skills/rust/draft.md"]
        );
        assert!(matches!(cause, FsError::PermissionDenied { .. }));
        assert_eq!(fs.read_file_text(&source).await.unwrap(), "final\n");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn existing_file_tools_work_against_attached_vfs_file_system() {
        let (blobs, _store, fs, _workspace_id) = test_attached_fs().await;
        let fs_ctx = FsToolContext::new(Arc::new(fs.clone()), blobs)
            .with_cwd(FsPath::new("/workspace").unwrap());

        let skill = invoke_read_file(
            &fs_ctx,
            ReadFileArgs {
                path: FsPath::new("/skills/rust/SKILL.md").unwrap().into(),
                offset: None,
                limit: None,
            },
        )
        .await
        .expect("read skill through mounted fs");
        assert_eq!(skill.text, "# Rust Skill");

        invoke_write_file(
            &fs_ctx,
            WriteFileArgs {
                path: FsPath::new("src/lib.rs").unwrap().into(),
                content: Some("pub fn alpha() {}\n".to_owned()),
                content_ref: None,
            },
        )
        .await
        .expect("write workspace through mounted fs");
        invoke_edit_file(
            &fs_ctx,
            EditFileArgs {
                path: FsPath::new("src/lib.rs").unwrap().into(),
                old_string: "alpha".to_owned(),
                new_string: "beta".to_owned(),
                replace_all: false,
            },
        )
        .await
        .expect("edit workspace through mounted fs");
        invoke_apply_patch(
            &fs_ctx,
            ApplyPatchArgs {
                patch: "*** Begin Patch\n*** Add File: notes.md\n+mounted\n*** End Patch"
                    .to_owned(),
            },
        )
        .await
        .expect("patch workspace through mounted fs");

        let grep = invoke_grep(
            &fs_ctx,
            GrepArgs {
                pattern: "beta".to_owned(),
                path: Some(FsPath::root().into()),
                include: Some("*.rs".to_owned()),
                case_sensitive: true,
                max_depth: None,
                limit: None,
            },
        )
        .await
        .expect("grep mounted fs");
        assert_eq!(
            grep.matches
                .iter()
                .map(|match_| match_.path.clone())
                .collect::<Vec<_>>(),
            vec![FsPath::new("/workspace/src/lib.rs").unwrap()]
        );

        let glob = invoke_glob(
            &fs_ctx,
            GlobArgs {
                pattern: "**/*.md".to_owned(),
                path: Some(FsPath::root().into()),
                max_depth: None,
                limit: None,
            },
        )
        .await
        .expect("glob mounted fs");
        assert_eq!(
            glob.matches,
            vec![
                FsPath::new("/skills/rust/SKILL.md").unwrap(),
                FsPath::new("/skills/rust/references/info.md").unwrap(),
                FsPath::new("/workspace/notes.md").unwrap(),
            ]
        );

        let listing = invoke_list_dir(
            &fs_ctx,
            ListDirArgs {
                path: Some(FsPath::root().into()),
            },
        )
        .await
        .expect("list mounted root");
        assert_eq!(listing.entries.len(), 2);
    }
}
