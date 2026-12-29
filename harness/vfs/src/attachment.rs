use std::sync::Arc;

use harness::{
    WorkspaceAccess, WorkspaceAttachment,
    storage::{BlobStore, BlobStoreError},
};

use crate::{
    VfsCatalogError, VfsError, VfsPath, VfsWorkspaceId, VfsWorkspaceRecord, VfsWorkspaceStore,
    tree_totals,
};

/// A session workspace attachment resolved against one coherent catalog view.
/// This value is transient and must never be persisted as session authority.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedWorkspaceAttachment {
    pub path: VfsPath,
    pub target: ResolvedWorkspaceAttachmentTarget,
    pub access: WorkspaceAccess,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResolvedWorkspaceAttachmentTarget {
    AvailableWorkspace {
        workspace: VfsWorkspaceRecord,
    },
    Unavailable {
        workspace_id: String,
        reason: String,
    },
}

impl ResolvedWorkspaceAttachment {
    pub fn is_available(&self) -> bool {
        !matches!(
            self.target,
            ResolvedWorkspaceAttachmentTarget::Unavailable { .. }
        )
    }

    pub fn unavailable_reason(&self) -> Option<&str> {
        match &self.target {
            ResolvedWorkspaceAttachmentTarget::Unavailable { reason, .. } => Some(reason),
            _ => None,
        }
    }

    pub fn is_writable(&self) -> bool {
        self.access == WorkspaceAccess::Edit
    }
}

/// Resolve declarations without turning missing catalog resources into a
/// global failure. Invalid durable identifiers remain request errors; missing
/// or unreadable targets become per-attachment unavailable projections. A store
/// that fails says nothing about a target, so that is an error to try again.
pub async fn resolve_workspace_attachments(
    blobs: Arc<dyn BlobStore>,
    workspace_store: Arc<dyn VfsWorkspaceStore>,
    attachments: &[WorkspaceAttachment],
) -> Result<Vec<ResolvedWorkspaceAttachment>, VfsCatalogError> {
    let mut resolved = Vec::with_capacity(attachments.len());
    for attachment in attachments {
        let path =
            VfsPath::parse(&attachment.path).map_err(|error| VfsCatalogError::InvalidInput {
                message: format!(
                    "invalid workspace attachment path {:?}: {error}",
                    attachment.path
                ),
            })?;
        let workspace_id =
            VfsWorkspaceId::try_new(attachment.workspace_id.clone()).map_err(|error| {
                VfsCatalogError::InvalidInput {
                    message: format!("invalid workspace attachment workspace id: {error}"),
                }
            })?;
        let unavailable = |reason: String| ResolvedWorkspaceAttachmentTarget::Unavailable {
            workspace_id: attachment.workspace_id.clone(),
            reason,
        };
        let target = match workspace_store.read_workspace(&workspace_id).await {
            Ok(workspace) => {
                match tree_totals(blobs.as_ref(), &workspace.head_snapshot_ref).await {
                    Ok(_) => ResolvedWorkspaceAttachmentTarget::AvailableWorkspace { workspace },
                    Err(VfsError::BlobStore(BlobStoreError::Store { message })) => {
                        return Err(VfsCatalogError::Store { message });
                    }
                    Err(error) => unavailable(error.to_string()),
                }
            }
            Err(error @ VfsCatalogError::Store { .. }) => return Err(error),
            Err(error) => unavailable(error.to_string()),
        };
        resolved.push(ResolvedWorkspaceAttachment {
            path,
            target,
            access: attachment.access,
        });
    }
    Ok(resolved)
}

#[cfg(test)]
mod tests {
    use harness::{
        BlobRef,
        storage::{BlobInfo, InMemoryBlobStore},
    };

    use super::*;
    use crate::{
        CommitWorkspace, CreateInlineSnapshotRequest, CreateVfsWorkspaceRecord,
        InMemoryWorkspaceStore, InlineFile, RevisionAuthor, VfsWorkspaceRevision,
        create_inline_snapshot,
    };

    #[tokio::test(flavor = "current_thread")]
    async fn deleting_an_attached_workspace_preserves_the_declaration_as_unavailable() {
        let blobs = Arc::new(InMemoryBlobStore::new());
        let store = Arc::new(InMemoryWorkspaceStore::default());
        let snapshot = create_inline_snapshot(
            blobs.as_ref(),
            None,
            CreateInlineSnapshotRequest::new(vec![
                InlineFile::new("README.md", b"hello".to_vec()).unwrap(),
            ]),
        )
        .await
        .unwrap();
        let workspace_id = VfsWorkspaceId::new("workspace-attached");
        store
            .create_workspace(CreateVfsWorkspaceRecord {
                workspace_id: workspace_id.clone(),
                display_name: None,
                base_snapshot_ref: None,
                head_snapshot_ref: snapshot.snapshot_ref,
                head_totals: snapshot.totals,
                author: RevisionAuthor::System,
                created_at_ms: 1,
            })
            .await
            .unwrap();
        let declaration = WorkspaceAttachment {
            path: "/workspace".to_owned(),
            workspace_id: workspace_id.to_string(),
            access: WorkspaceAccess::Edit,
        };

        let available = resolve_workspace_attachments(
            blobs.clone(),
            store.clone(),
            std::slice::from_ref(&declaration),
        )
        .await
        .unwrap();
        assert!(available[0].is_available());

        store.delete_workspace(&workspace_id).await.unwrap();
        let unavailable =
            resolve_workspace_attachments(blobs, store, std::slice::from_ref(&declaration))
                .await
                .unwrap();
        assert!(!unavailable[0].is_available());
        assert_eq!(
            unavailable[0].target,
            ResolvedWorkspaceAttachmentTarget::Unavailable {
                workspace_id: declaration.workspace_id,
                reason: format!("vfs catalog workspace not found: {workspace_id}"),
            }
        );
    }

    /// Every call fails, as during an outage.
    struct Down;

    fn outage() -> VfsCatalogError {
        VfsCatalogError::Store {
            message: "no connection".to_owned(),
        }
    }

    fn blob_outage() -> BlobStoreError {
        BlobStoreError::Store {
            message: "no connection".to_owned(),
        }
    }

    #[async_trait::async_trait]
    impl BlobStore for Down {
        async fn put_bytes(&self, _: Vec<u8>) -> Result<BlobRef, BlobStoreError> {
            Err(blob_outage())
        }

        async fn read_bytes(&self, _: &BlobRef) -> Result<Vec<u8>, BlobStoreError> {
            Err(blob_outage())
        }

        async fn has_blob(&self, _: &BlobRef) -> Result<bool, BlobStoreError> {
            Err(blob_outage())
        }

        async fn stat_blob(&self, _: &BlobRef) -> Result<BlobInfo, BlobStoreError> {
            Err(blob_outage())
        }
    }

    #[async_trait::async_trait]
    impl VfsWorkspaceStore for Down {
        async fn create_workspace(
            &self,
            _: CreateVfsWorkspaceRecord,
        ) -> Result<VfsWorkspaceRecord, VfsCatalogError> {
            Err(outage())
        }

        async fn read_workspace(
            &self,
            _: &VfsWorkspaceId,
        ) -> Result<VfsWorkspaceRecord, VfsCatalogError> {
            Err(outage())
        }

        async fn list_workspaces(&self) -> Result<Vec<VfsWorkspaceRecord>, VfsCatalogError> {
            Err(outage())
        }

        async fn commit_workspace(
            &self,
            _: CommitWorkspace,
        ) -> Result<VfsWorkspaceRecord, VfsCatalogError> {
            Err(outage())
        }

        async fn list_revisions(
            &self,
            _: &VfsWorkspaceId,
            _: Option<u64>,
            _: usize,
        ) -> Result<Vec<VfsWorkspaceRevision>, VfsCatalogError> {
            Err(outage())
        }

        async fn read_revision(
            &self,
            _: &VfsWorkspaceId,
            _: u64,
        ) -> Result<VfsWorkspaceRevision, VfsCatalogError> {
            Err(outage())
        }

        async fn delete_workspace(
            &self,
            _: &VfsWorkspaceId,
        ) -> Result<VfsWorkspaceRecord, VfsCatalogError> {
            Err(outage())
        }
    }

    /// Nobody may conclude from an outage that a workspace is gone.
    #[tokio::test(flavor = "current_thread")]
    async fn a_store_that_fails_is_an_error_and_no_unavailable_workspace() {
        let store = Arc::new(InMemoryWorkspaceStore::default());
        let workspace_id = VfsWorkspaceId::new("workspace-attached");
        store
            .create_workspace(CreateVfsWorkspaceRecord {
                workspace_id: workspace_id.clone(),
                display_name: None,
                base_snapshot_ref: None,
                head_snapshot_ref: BlobRef::from_bytes(b"tree"),
                head_totals: crate::VfsTotals { files: 0, bytes: 0 },
                author: RevisionAuthor::System,
                created_at_ms: 1,
            })
            .await
            .unwrap();
        let attached = [WorkspaceAttachment {
            path: "/workspace".to_owned(),
            workspace_id: workspace_id.to_string(),
            access: WorkspaceAccess::Edit,
        }];
        let blobs = Arc::new(InMemoryBlobStore::new());
        let failed = resolve_workspace_attachments(blobs.clone(), Arc::new(Down), &attached);
        assert!(matches!(failed.await, Err(VfsCatalogError::Store { .. })));
        let failed = resolve_workspace_attachments(Arc::new(Down), store.clone(), &attached);
        assert!(matches!(failed.await, Err(VfsCatalogError::Store { .. })));
        // A snapshot that is gone says something about this workspace.
        let resolved = resolve_workspace_attachments(blobs, store, &attached).await;
        assert!(!resolved.unwrap()[0].is_available());
    }
}
