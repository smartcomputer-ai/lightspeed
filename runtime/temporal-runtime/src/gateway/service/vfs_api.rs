use super::*;

impl GatewayAgentApi {
    pub(super) async fn create_vfs_workspace_record(
        &self,
        params: VfsWorkspaceCreateParams,
    ) -> Result<VfsWorkspaceRecord, AgentApiError> {
        let (snapshot_ref, head_totals) = match params.snapshot_ref {
            Some(snapshot_ref) => {
                let snapshot_ref = parse_blob_ref(&snapshot_ref)?;
                let totals = self.admit_vfs_snapshot(&snapshot_ref).await?;
                (snapshot_ref, totals)
            }
            None => {
                let empty = vfs::edit_tree(
                    self.store.as_ref(),
                    Some(self.store.as_ref()),
                    None,
                    Vec::new(),
                )
                .await
                .map_err(map_vfs_commit_error)?;
                (empty.snapshot_ref, empty.totals)
            }
        };
        self.record_vfs_snapshot_if_missing(
            snapshot_ref.clone(),
            VfsSnapshotSource::new("api_snapshot").with_subject("vfs/workspaces/create"),
            None,
        )
        .await?;

        let workspace_id = match params.workspace_id {
            Some(workspace_id) => VfsWorkspaceId::try_new(workspace_id).map_err(|error| {
                AgentApiError::invalid_request(format!("invalid vfs workspace id: {error}"))
            })?,
            None => self.allocate_vfs_workspace_id(),
        };
        self.store
            .create_workspace(CreateVfsWorkspaceRecord {
                workspace_id,
                display_name: params.display_name,
                base_snapshot_ref: Some(snapshot_ref.clone()),
                head_snapshot_ref: snapshot_ref,
                head_totals,
                author: request_author(),
                created_at_ms: now_ms()?,
            })
            .await
            .map_err(map_vfs_catalog_error)
    }

    /// A caller can name any blob as a snapshot, also lists that it made itself.
    async fn admit_vfs_snapshot(
        &self,
        snapshot_ref: &BlobRef,
    ) -> Result<vfs::VfsTotals, AgentApiError> {
        vfs::admit_tree(self.store.as_ref(), self.store.as_ref(), snapshot_ref)
            .await
            .map_err(map_vfs_read_error)
    }

    pub(super) async fn read_vfs_workspace_record(
        &self,
        params: VfsWorkspaceReadParams,
    ) -> Result<VfsWorkspaceRecord, AgentApiError> {
        let workspace_id = parse_vfs_workspace_id(params.workspace_id)?;
        self.store
            .read_workspace(&workspace_id)
            .await
            .map_err(map_vfs_catalog_error)
    }

    pub(super) async fn list_vfs_workspace_records(
        &self,
    ) -> Result<Vec<VfsWorkspaceRecord>, AgentApiError> {
        self.store
            .list_workspaces()
            .await
            .map_err(map_vfs_catalog_error)
    }

    pub(super) async fn update_vfs_workspace_record(
        &self,
        params: VfsWorkspaceUpdateParams,
    ) -> Result<VfsWorkspaceRecord, AgentApiError> {
        let workspace_id = parse_vfs_workspace_id(params.workspace_id)?;
        let snapshot_ref = parse_blob_ref(&params.snapshot_ref)?;
        let totals = self.admit_vfs_snapshot(&snapshot_ref).await?;
        self.record_vfs_snapshot_if_missing(
            snapshot_ref.clone(),
            VfsSnapshotSource::new("api_workspace_update").with_subject("vfs/workspaces/update"),
            None,
        )
        .await?;
        self.store
            .commit_workspace(CommitWorkspace {
                workspace_id,
                expected_revision: params.expected_revision,
                display_name: params.display_name,
                revisions: vec![vfs::NewRevision {
                    snapshot_ref,
                    totals,
                    kind: vfs::RevisionKind::Change,
                    author: request_author(),
                    source_revision: None,
                }],
                updated_at_ms: now_ms()?,
            })
            .await
            .map_err(map_vfs_catalog_error)
    }

    pub(super) async fn delete_vfs_workspace_record(
        &self,
        params: VfsWorkspaceDeleteParams,
    ) -> Result<VfsWorkspaceRecord, AgentApiError> {
        let workspace_id = parse_vfs_workspace_id(params.workspace_id)?;
        self.store
            .delete_workspace(&workspace_id)
            .await
            .map_err(map_vfs_catalog_error)
    }

    pub(super) async fn record_vfs_snapshot(
        &self,
        snapshot_ref: BlobRef,
        source: VfsSnapshotSource,
        display_name: Option<String>,
    ) -> Result<(), AgentApiError> {
        self.store
            .record_snapshot(VfsSnapshotRecord {
                snapshot_ref,
                source,
                display_name,
                created_at_ms: now_ms()?,
            })
            .await
            .map_err(map_vfs_catalog_error)
    }

    pub(super) async fn record_vfs_snapshot_if_missing(
        &self,
        snapshot_ref: BlobRef,
        source: VfsSnapshotSource,
        display_name: Option<String>,
    ) -> Result<(), AgentApiError> {
        match self.store.read_snapshot(&snapshot_ref).await {
            Ok(_) => Ok(()),
            Err(VfsCatalogError::NotFound { .. }) => {
                self.record_vfs_snapshot(snapshot_ref, source, display_name)
                    .await
            }
            Err(error) => Err(map_vfs_catalog_error(error)),
        }
    }

    pub(super) fn allocate_vfs_workspace_id(&self) -> VfsWorkspaceId {
        VfsWorkspaceId::new(format!("workspace_{}", uuid::Uuid::new_v4().simple()))
    }
}

pub(super) async fn commit_vfs_snapshot(
    store: &dyn BlobStore,
    blob_graph: Option<&dyn harness::storage::BlobGraphStore>,
    params: VfsSnapshotCommitParams,
) -> Result<VfsSnapshotCommitResponse, AgentApiError> {
    let manifest: vfs::VfsSnapshotManifest =
        serde_json::from_value(params.manifest).map_err(|error| {
            AgentApiError::invalid_request(format!("invalid vfs snapshot manifest: {error}"))
        })?;
    manifest
        .validate()
        .map_err(|error| AgentApiError::invalid_request(error.to_string()))?;
    validate_vfs_manifest_blob_refs(store, &manifest).await?;
    let result = vfs::commit_snapshot_manifest(store, blob_graph, &manifest)
        .await
        .map_err(map_vfs_commit_error)?;
    Ok(VfsSnapshotCommitResponse {
        snapshot_ref: result.snapshot_ref.as_str().to_owned(),
        files: result.totals.files,
        bytes: result.totals.bytes,
    })
}

pub(super) async fn read_vfs_snapshot(
    store: &dyn BlobStore,
    params: VfsSnapshotReadParams,
) -> Result<VfsSnapshotReadResponse, AgentApiError> {
    let snapshot_ref = parse_blob_ref(&params.snapshot_ref)?;
    let info = store
        .stat_blob(&snapshot_ref)
        .await
        .map_err(map_blob_read_error)?;
    if info.byte_len > vfs::MAX_LIST_BYTES {
        return Err(AgentApiError::invalid_request(format!(
            "blob {snapshot_ref} is too large for a snapshot"
        )));
    }
    let manifest = vfs::read_snapshot_manifest(store, &snapshot_ref)
        .await
        .map_err(map_vfs_read_error)?;
    let manifest_value = serde_json::to_value(&manifest)
        .map_err(|error| AgentApiError::internal(format!("failed to encode manifest: {error}")))?;
    Ok(VfsSnapshotReadResponse {
        snapshot_ref: snapshot_ref.as_str().to_owned(),
        files: manifest.totals.files,
        bytes: manifest.totals.bytes,
        manifest: manifest_value,
    })
}

pub(in crate::gateway) fn vfs_workspace_view(record: VfsWorkspaceRecord) -> VfsWorkspaceView {
    VfsWorkspaceView {
        workspace_id: record.workspace_id.as_str().to_owned(),
        display_name: record.display_name,
        base_snapshot_ref: record
            .base_snapshot_ref
            .map(|blob_ref| blob_ref.as_str().to_owned()),
        head_snapshot_ref: record.head_snapshot_ref.as_str().to_owned(),
        files: record.head_totals.files,
        bytes: record.head_totals.bytes,
        revision: record.revision,
        created_at_ms: record.created_at_ms,
        updated_at_ms: record.updated_at_ms,
    }
}

/// Who a change through the API is from: the actor that the caller named.
pub(super) fn request_author() -> vfs::RevisionAuthor {
    match crate::gateway::request_context::request_attribution() {
        Ok(api::Attribution::Actor { id }) => vfs::RevisionAuthor::Principal { id },
        _ => vfs::RevisionAuthor::System,
    }
}

const DEFAULT_REVISION_LIMIT: u32 = 50;
const MAX_REVISION_LIMIT: u32 = 200;

pub(super) async fn list_vfs_workspace_revisions(
    workspaces: &dyn vfs::VfsWorkspaceStore,
    params: VfsWorkspaceRevisionListParams,
) -> Result<VfsWorkspaceRevisionListResponse, AgentApiError> {
    let workspace_id = parse_vfs_workspace_id(params.workspace_id)?;
    let limit = params
        .limit
        .unwrap_or(DEFAULT_REVISION_LIMIT)
        .clamp(1, MAX_REVISION_LIMIT) as usize;
    // One more tells whether there is another page.
    let mut revisions = workspaces
        .list_revisions(&workspace_id, params.before, limit + 1)
        .await
        .map_err(map_vfs_catalog_error)?;
    let next_before = (revisions.len() > limit).then(|| {
        revisions.truncate(limit);
        revisions.last().map(|revision| revision.revision)
    });
    Ok(VfsWorkspaceRevisionListResponse {
        revisions: revisions.into_iter().map(revision_view).collect(),
        next_before: next_before.flatten(),
    })
}

pub(super) async fn restore_vfs_workspace_revision(
    blobs: &dyn BlobStore,
    workspaces: &dyn vfs::VfsWorkspaceStore,
    author: vfs::RevisionAuthor,
    params: VfsWorkspaceRevisionRestoreParams,
) -> Result<VfsWorkspaceRecord, AgentApiError> {
    let workspace_id = parse_vfs_workspace_id(params.workspace_id)?;
    let source = workspaces
        .read_revision(&workspace_id, params.revision)
        .await
        .map_err(map_vfs_catalog_error)?;
    // The revision may be deleted while it is restored. Its state then has to
    // outlast the sweep until the new one is there.
    blobs
        .retain_blob(&source.snapshot_ref)
        .await
        .map_err(map_blob_store_error)?;
    workspaces
        .commit_workspace(CommitWorkspace {
            workspace_id,
            expected_revision: params.expected_revision,
            display_name: None,
            revisions: vec![vfs::NewRevision {
                snapshot_ref: source.snapshot_ref,
                totals: source.totals,
                kind: vfs::RevisionKind::Restore,
                author,
                source_revision: Some(params.revision),
            }],
            updated_at_ms: now_ms()?,
        })
        .await
        .map_err(map_vfs_catalog_error)
}

fn revision_view(revision: vfs::VfsWorkspaceRevision) -> VfsWorkspaceRevisionView {
    VfsWorkspaceRevisionView {
        revision: revision.revision,
        snapshot_ref: revision.snapshot_ref.as_str().to_owned(),
        files: revision.totals.files,
        bytes: revision.totals.bytes,
        created_at_ms: revision.created_at_ms,
        kind: match revision.kind {
            vfs::RevisionKind::Change => VfsWorkspaceRevisionKind::Change,
            vfs::RevisionKind::KeptVersion => VfsWorkspaceRevisionKind::KeptVersion,
            vfs::RevisionKind::Restore => VfsWorkspaceRevisionKind::Restore,
        },
        author: match revision.author {
            vfs::RevisionAuthor::Principal { id } => VfsWorkspaceRevisionAuthor::Principal { id },
            vfs::RevisionAuthor::Session { id } => VfsWorkspaceRevisionAuthor::Session { id },
            vfs::RevisionAuthor::Environment { id } => {
                VfsWorkspaceRevisionAuthor::Environment { id }
            }
            vfs::RevisionAuthor::System => VfsWorkspaceRevisionAuthor::System,
        },
        source_revision: revision.source_revision,
    }
}

pub(super) async fn validate_vfs_manifest_blob_refs(
    store: &dyn BlobStore,
    manifest: &vfs::VfsSnapshotManifest,
) -> Result<(), AgentApiError> {
    let (blob_refs, declared): (Vec<_>, Vec<_>) = vfs::manifest_blob_sizes(manifest)
        .map_err(|error| AgentApiError::invalid_request(error.to_string()))?
        .into_iter()
        .unzip();
    // The manifest is about to name these files, so the files are admitted
    // again: one store call checks that each exists and renews its grace.
    let stored = store
        .retain_blobs(&blob_refs)
        .await
        .map_err(map_vfs_manifest_blob_error)?;
    for ((blob_ref, expected_bytes), stored_bytes) in blob_refs.iter().zip(declared).zip(stored) {
        if stored_bytes != expected_bytes {
            return Err(AgentApiError::invalid_request(format!(
                "vfs manifest file size for {blob_ref} is {expected_bytes}, but stored blob size is {stored_bytes}"
            )));
        }
    }
    Ok(())
}
