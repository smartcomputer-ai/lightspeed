use harness::{WorkspaceAccess, WorkspaceAttachment};
use vfs::{
    CreateVfsWorkspaceRecord, EditedTree, ResolvedWorkspaceAttachment,
    ResolvedWorkspaceAttachmentTarget, RevisionAuthor, VfsPath, VfsWorkspaceId, VfsWorkspaceStore,
};

/// Create a workspace with the files of `snapshot` and attach it read-only at `path`: as a
/// session's configuration names it, and resolved.
pub async fn attach_snapshot(
    store: &dyn VfsWorkspaceStore,
    workspace_id: &str,
    snapshot: &EditedTree,
    path: &str,
) -> (WorkspaceAttachment, ResolvedWorkspaceAttachment) {
    let workspace = store
        .create_workspace(CreateVfsWorkspaceRecord {
            workspace_id: VfsWorkspaceId::new(workspace_id),
            display_name: None,
            base_snapshot_ref: None,
            head_snapshot_ref: snapshot.snapshot_ref.clone(),
            head_totals: snapshot.totals,
            author: RevisionAuthor::System,
            created_at_ms: 1,
        })
        .await
        .expect("create workspace");
    let access = WorkspaceAccess::Read;
    (
        WorkspaceAttachment {
            path: path.to_owned(),
            workspace_id: workspace_id.to_owned(),
            access,
        },
        ResolvedWorkspaceAttachment {
            path: VfsPath::parse(path).expect("attachment path"),
            target: ResolvedWorkspaceAttachmentTarget::AvailableWorkspace { workspace },
            access,
        },
    )
}
