//! Prompt root resolution for CAS-backed VFS workspace attachments.

use std::{collections::BTreeSet, sync::Arc};

use harness::storage::BlobStore;
use thiserror::Error;
use vfs::{
    ResolvedWorkspaceAttachment, ResolvedWorkspaceAttachmentTarget, VfsPath, VfsWorkspaceId,
    VfsWorkspaceStore,
};

use crate::{
    fs::{AttachedVfsFileSystem, FileSystem, FsError, FsPath},
    prompts::{PromptRoot, PromptRootInput, PromptRootSource, PromptWarning, PromptWarningKind},
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VfsPromptRootSpec {
    pub root_id: String,
    pub root_path: VfsPath,
}

impl VfsPromptRootSpec {
    pub fn new(root_id: impl Into<String>, root_path: VfsPath) -> Self {
        Self {
            root_id: root_id.into(),
            root_path,
        }
    }
}

pub struct AttachedVfsPromptRoots {
    fs: AttachedVfsFileSystem,
    roots: Vec<PromptRoot>,
    warnings: Vec<PromptWarning>,
}

impl AttachedVfsPromptRoots {
    pub fn fs(&self) -> &AttachedVfsFileSystem {
        &self.fs
    }

    pub fn roots(&self) -> &[PromptRoot] {
        &self.roots
    }

    pub fn warnings(&self) -> &[PromptWarning] {
        &self.warnings
    }

    pub fn into_parts(self) -> (AttachedVfsFileSystem, Vec<PromptRoot>, Vec<PromptWarning>) {
        (self.fs, self.roots, self.warnings)
    }

    pub fn inputs(&self) -> Vec<PromptRootInput<'_>> {
        self.roots
            .iter()
            .cloned()
            .map(|root| PromptRootInput {
                root,
                fs: &self.fs as &dyn FileSystem,
            })
            .collect()
    }

    pub async fn existing_directory_inputs(
        &self,
    ) -> Result<Vec<PromptRootInput<'_>>, PromptVfsRootError> {
        let mut inputs = Vec::new();
        for root in &self.roots {
            match self.fs.get_metadata(&root.root_path).await {
                Ok(metadata) if metadata.is_directory => inputs.push(PromptRootInput {
                    root: root.clone(),
                    fs: &self.fs as &dyn FileSystem,
                }),
                Ok(_) | Err(FsError::NotFound { .. }) => {}
                Err(error) => {
                    return Err(PromptVfsRootError::Filesystem {
                        message: error.to_string(),
                    });
                }
            }
        }
        Ok(inputs)
    }
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum PromptVfsRootError {
    #[error("duplicate VFS prompt root id {root_id}")]
    DuplicateRootId { root_id: String },

    #[error("VFS prompt root {root_id} at {root_path} is not under a workspace attachment")]
    UnattachedRoot { root_id: String, root_path: VfsPath },

    #[error("invalid VFS prompt root {root_id} at {root_path}: {message}")]
    InvalidRootPath {
        root_id: String,
        root_path: VfsPath,
        message: String,
    },

    #[error("failed to build attached VFS filesystem: {message}")]
    Filesystem { message: String },

    #[error("failed to read VFS workspace {workspace_id}: {message}")]
    Workspace {
        workspace_id: VfsWorkspaceId,
        message: String,
    },
}

pub async fn resolve_attached_vfs_prompt_roots(
    blobs: Arc<dyn BlobStore>,
    workspace_store: Arc<dyn VfsWorkspaceStore>,
    attachments: Vec<ResolvedWorkspaceAttachment>,
    specs: Vec<VfsPromptRootSpec>,
) -> Result<AttachedVfsPromptRoots, PromptVfsRootError> {
    validate_specs(&specs)?;
    let fs = AttachedVfsFileSystem::new(blobs, workspace_store, attachments).map_err(|error| {
        PromptVfsRootError::Filesystem {
            message: error.to_string(),
        }
    })?;

    let mut roots = Vec::with_capacity(specs.len());
    let mut warnings = Vec::new();
    for spec in specs {
        if let Some(attachment) = attachment_for_root(fs.attachments(), &spec.root_path)
            && let ResolvedWorkspaceAttachmentTarget::Unavailable { reason, .. } =
                &attachment.target
        {
            warnings.push(PromptWarning::new(
                spec.root_id.clone(),
                Some(spec.root_path.to_string()),
                PromptWarningKind::UnavailableWorkspaceAttachment {
                    reason: reason.clone(),
                },
            ));
        }
        if let Some(root) = resolve_root(fs.attachments(), spec).await? {
            roots.push(root);
        }
    }

    Ok(AttachedVfsPromptRoots {
        fs,
        roots,
        warnings,
    })
}

/// The folders with instructions in each attached workspace.
pub fn workspace_prompt_root_specs(
    attachments: &[ResolvedWorkspaceAttachment],
) -> Vec<VfsPromptRootSpec> {
    attachments
        .iter()
        .flat_map(|attachment| {
            [".lightspeed/prompts", ".agents/prompts"].map(|suffix| {
                let path = append_vfs_path(&attachment.path, suffix);
                VfsPromptRootSpec::new(format!("workspace-{}", path.components().join("-")), path)
            })
        })
        .collect()
}

fn append_vfs_path(base: &VfsPath, suffix: &str) -> VfsPath {
    VfsPath::parse(format!("{}/{suffix}", base.as_str().trim_end_matches('/')))
        .expect("conventional VFS prompt root path")
}

fn validate_specs(specs: &[VfsPromptRootSpec]) -> Result<(), PromptVfsRootError> {
    let mut seen = BTreeSet::new();
    for spec in specs {
        if !seen.insert(spec.root_id.as_str()) {
            return Err(PromptVfsRootError::DuplicateRootId {
                root_id: spec.root_id.clone(),
            });
        }
    }
    Ok(())
}

async fn resolve_root(
    attachments: &[ResolvedWorkspaceAttachment],
    spec: VfsPromptRootSpec,
) -> Result<Option<PromptRoot>, PromptVfsRootError> {
    let attachment = attachment_for_root(attachments, &spec.root_path).ok_or_else(|| {
        PromptVfsRootError::UnattachedRoot {
            root_id: spec.root_id.clone(),
            root_path: spec.root_path.clone(),
        }
    })?;
    let root_path = FsPath::new(spec.root_path.as_str()).map_err(|error| {
        PromptVfsRootError::InvalidRootPath {
            root_id: spec.root_id.clone(),
            root_path: spec.root_path.clone(),
            message: error.to_string(),
        }
    })?;
    let source = match &attachment.target {
        ResolvedWorkspaceAttachmentTarget::AvailableWorkspace { workspace } => {
            PromptRootSource::AttachedWorkspace {
                workspace_id: workspace.workspace_id.clone(),
                workspace_head_ref: workspace.head_snapshot_ref.clone(),
                workspace_revision: workspace.revision,
                attachment_path: attachment.path.clone(),
            }
        }
        ResolvedWorkspaceAttachmentTarget::Unavailable { .. } => return Ok(None),
    };

    Ok(Some(PromptRoot {
        root_id: spec.root_id,
        root_path,
        source,
        access: attachment.access,
    }))
}

fn attachment_for_root<'a>(
    attachments: &'a [ResolvedWorkspaceAttachment],
    root_path: &VfsPath,
) -> Option<&'a ResolvedWorkspaceAttachment> {
    attachments
        .iter()
        .find(|attachment| root_path.starts_with(&attachment.path))
}

#[cfg(test)]
mod tests {

    use harness::{BlobRef, WorkspaceAccess, storage::InMemoryBlobStore};
    use vfs::{
        CreateInlineSnapshotRequest, CreateVfsWorkspaceRecord, InMemoryWorkspaceStore, InlineFile,
        ResolvedWorkspaceAttachment, ResolvedWorkspaceAttachmentTarget, RevisionAuthor,
        VfsWorkspaceRecord, create_inline_snapshot,
    };

    use super::*;
    use crate::prompts::build_prompt_instructions;

    #[tokio::test]
    async fn resolves_workspace_prompt_roots_and_reads_instructions() {
        let blobs = Arc::new(InMemoryBlobStore::new());
        let workspace_store = Arc::new(InMemoryWorkspaceStore::default());
        let snapshot = create_inline_snapshot(
            blobs.as_ref(),
            None,
            CreateInlineSnapshotRequest::new(vec![
                InlineFile::new(
                    ".lightspeed/prompts/instructions.md",
                    b"Project instructions\n".to_vec(),
                )
                .unwrap(),
            ]),
        )
        .await
        .expect("snapshot");
        let workspace_id = VfsWorkspaceId::new("workspace_1");
        let workspace = workspace_store
            .create_workspace(CreateVfsWorkspaceRecord {
                workspace_id: workspace_id.clone(),
                display_name: None,
                base_snapshot_ref: Some(snapshot.snapshot_ref.clone()),
                head_snapshot_ref: snapshot.snapshot_ref.clone(),
                head_totals: snapshot.totals,
                author: RevisionAuthor::System,
                created_at_ms: 1,
            })
            .await
            .expect("workspace");
        let attachments = vec![resolved_attachment(
            "/workspace",
            ResolvedWorkspaceAttachmentTarget::AvailableWorkspace { workspace },
            WorkspaceAccess::Edit,
        )];
        let specs = workspace_prompt_root_specs(&attachments);

        let resolved =
            resolve_attached_vfs_prompt_roots(blobs.clone(), workspace_store, attachments, specs)
                .await
                .expect("resolve roots");
        let inputs = resolved
            .existing_directory_inputs()
            .await
            .expect("existing roots");

        assert_eq!(inputs.len(), 1);
        let build = build_prompt_instructions(
            blobs.as_ref(),
            None,
            &inputs,
            crate::prompts::PromptAssemblyLimits::default(),
        )
        .await
        .expect("build prompt");

        assert_eq!(build.entries.len(), 1);
        assert_eq!(
            build.entries[0].content_ref,
            BlobRef::from_bytes(b"Project instructions\n")
        );
        assert!(matches!(
            &build.report.sources[0].source,
            crate::prompts::PromptSourceLocation::AttachedWorkspace {
                workspace_id: source_workspace_id,
                workspace_revision,
                source_attachment_path,
                prompt_file_path,
                ..
            } if source_workspace_id == &workspace_id
                && *workspace_revision == 0
                && source_attachment_path.as_str() == "/workspace"
                && prompt_file_path.as_str() == "/workspace/.lightspeed/prompts/instructions.md"
        ));
        assert!(build.report.sources[0].writable);
    }

    #[test]
    fn prompt_roots_cover_every_attached_workspace() {
        let roots = workspace_prompt_root_specs(&[
            resolved_attachment(
                "/workspace",
                ResolvedWorkspaceAttachmentTarget::AvailableWorkspace {
                    workspace: workspace_record("workspace_1", BlobRef::from_bytes(b"head")),
                },
                WorkspaceAccess::Edit,
            ),
            resolved_attachment(
                "/notes",
                ResolvedWorkspaceAttachmentTarget::AvailableWorkspace {
                    workspace: workspace_record("workspace_2", BlobRef::from_bytes(b"other")),
                },
                WorkspaceAccess::Read,
            ),
        ]);

        assert_eq!(
            roots
                .iter()
                .map(|root| root.root_path.as_str())
                .collect::<Vec<_>>(),
            vec![
                "/workspace/.lightspeed/prompts",
                "/workspace/.agents/prompts",
                "/notes/.lightspeed/prompts",
                "/notes/.agents/prompts"
            ]
        );
    }

    fn resolved_attachment(
        path: &str,
        target: ResolvedWorkspaceAttachmentTarget,
        access: WorkspaceAccess,
    ) -> ResolvedWorkspaceAttachment {
        ResolvedWorkspaceAttachment {
            path: VfsPath::parse(path).unwrap(),
            target,
            access,
        }
    }

    fn workspace_record(workspace_id: &str, head_snapshot_ref: BlobRef) -> VfsWorkspaceRecord {
        VfsWorkspaceRecord {
            workspace_id: VfsWorkspaceId::new(workspace_id),
            display_name: None,
            base_snapshot_ref: None,
            head_snapshot_ref,
            head_totals: vfs::VfsTotals::default(),
            revision: 0,
            created_at_ms: 1,
            updated_at_ms: 1,
        }
    }
}
