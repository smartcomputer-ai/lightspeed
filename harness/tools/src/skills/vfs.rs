//! Skill catalog root resolution for CAS-backed VFS workspace attachments.

use std::{collections::BTreeSet, sync::Arc};

use harness::storage::BlobStore;
use thiserror::Error;
use vfs::{
    ResolvedWorkspaceAttachment, ResolvedWorkspaceAttachmentTarget, VfsPath, VfsWorkspaceId,
    VfsWorkspaceStore,
};

use crate::{
    fs::{AttachedVfsFileSystem, FileSystem, FsError, FsPath},
    skills::{
        SkillCatalogRoot, SkillCatalogRootInput, SkillCatalogRootSource, SkillLoadWarning,
        SkillLoadWarningKind, SkillScope, SkillTrustLevel,
    },
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VfsSkillRootSpec {
    pub root_id: String,
    pub root_path: VfsPath,
    pub trust: SkillTrustLevel,
    pub scope: SkillScope,
}

impl VfsSkillRootSpec {
    pub fn new(
        root_id: impl Into<String>,
        root_path: VfsPath,
        trust: SkillTrustLevel,
        scope: SkillScope,
    ) -> Self {
        Self {
            root_id: root_id.into(),
            root_path,
            trust,
            scope,
        }
    }
}

pub struct AttachedVfsSkillCatalogRoots {
    fs: AttachedVfsFileSystem,
    roots: Vec<SkillCatalogRoot>,
    warnings: Vec<SkillLoadWarning>,
}

impl AttachedVfsSkillCatalogRoots {
    pub fn fs(&self) -> &AttachedVfsFileSystem {
        &self.fs
    }

    pub fn roots(&self) -> &[SkillCatalogRoot] {
        &self.roots
    }

    pub fn warnings(&self) -> &[SkillLoadWarning] {
        &self.warnings
    }

    pub fn into_parts(
        self,
    ) -> (
        AttachedVfsFileSystem,
        Vec<SkillCatalogRoot>,
        Vec<SkillLoadWarning>,
    ) {
        (self.fs, self.roots, self.warnings)
    }

    pub fn inputs(&self) -> Vec<SkillCatalogRootInput<'_>> {
        self.roots
            .iter()
            .cloned()
            .map(|root| SkillCatalogRootInput {
                root,
                fs: &self.fs as &dyn FileSystem,
            })
            .collect()
    }

    pub async fn existing_directory_inputs(
        &self,
    ) -> Result<Vec<SkillCatalogRootInput<'_>>, SkillVfsRootError> {
        let mut inputs = Vec::new();
        for root in &self.roots {
            match self.fs.get_metadata(&root.root_path).await {
                Ok(metadata) if metadata.is_directory => inputs.push(SkillCatalogRootInput {
                    root: root.clone(),
                    fs: &self.fs as &dyn FileSystem,
                }),
                Ok(_) | Err(FsError::NotFound { .. }) => {}
                Err(error) => {
                    return Err(SkillVfsRootError::Filesystem {
                        message: error.to_string(),
                    });
                }
            }
        }
        Ok(inputs)
    }
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum SkillVfsRootError {
    #[error("duplicate VFS skill root id {root_id}")]
    DuplicateRootId { root_id: String },

    #[error("VFS skill root {root_id} at {root_path} is not under a workspace attachment")]
    UnattachedRoot { root_id: String, root_path: VfsPath },

    #[error("invalid VFS skill root {root_id} at {root_path}: {message}")]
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

pub async fn resolve_attached_vfs_skill_roots(
    blobs: Arc<dyn BlobStore>,
    workspace_store: Arc<dyn VfsWorkspaceStore>,
    attachments: Vec<ResolvedWorkspaceAttachment>,
    specs: Vec<VfsSkillRootSpec>,
) -> Result<AttachedVfsSkillCatalogRoots, SkillVfsRootError> {
    validate_specs(&specs)?;
    let fs = AttachedVfsFileSystem::new(blobs, workspace_store, attachments).map_err(|error| {
        SkillVfsRootError::Filesystem {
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
            warnings.push(SkillLoadWarning::new(
                spec.root_id.clone(),
                Some(spec.root_path.to_string()),
                SkillLoadWarningKind::UnavailableWorkspaceAttachment {
                    reason: reason.clone(),
                },
            ));
        }
        if let Some(root) = resolve_root(fs.attachments(), spec).await? {
            roots.push(root);
        }
    }

    Ok(AttachedVfsSkillCatalogRoots {
        fs,
        roots,
        warnings,
    })
}

/// The folders with skills in each attached workspace.
pub fn workspace_skill_root_specs(
    attachments: &[ResolvedWorkspaceAttachment],
) -> Vec<VfsSkillRootSpec> {
    attachments
        .iter()
        .flat_map(|attachment| {
            [".agents/skills", ".lightspeed/skills"].map(|suffix| {
                let base = attachment.path.as_str().trim_end_matches('/');
                let path = VfsPath::parse(format!("{base}/{suffix}"))
                    .expect("conventional VFS skill root path");
                VfsSkillRootSpec::new(
                    format!("workspace-{}", path.components().join("-")),
                    path,
                    SkillTrustLevel::Project,
                    SkillScope::Global,
                )
            })
        })
        .collect()
}

fn validate_specs(specs: &[VfsSkillRootSpec]) -> Result<(), SkillVfsRootError> {
    let mut seen = BTreeSet::new();
    for spec in specs {
        if !seen.insert(spec.root_id.as_str()) {
            return Err(SkillVfsRootError::DuplicateRootId {
                root_id: spec.root_id.clone(),
            });
        }
    }
    Ok(())
}

async fn resolve_root(
    attachments: &[ResolvedWorkspaceAttachment],
    spec: VfsSkillRootSpec,
) -> Result<Option<SkillCatalogRoot>, SkillVfsRootError> {
    let attachment = attachment_for_root(attachments, &spec.root_path).ok_or_else(|| {
        SkillVfsRootError::UnattachedRoot {
            root_id: spec.root_id.clone(),
            root_path: spec.root_path.clone(),
        }
    })?;
    let root_path = FsPath::new(spec.root_path.as_str()).map_err(|error| {
        SkillVfsRootError::InvalidRootPath {
            root_id: spec.root_id.clone(),
            root_path: spec.root_path.clone(),
            message: error.to_string(),
        }
    })?;
    let source = match &attachment.target {
        ResolvedWorkspaceAttachmentTarget::AvailableWorkspace { workspace } => {
            SkillCatalogRootSource::AttachedWorkspace {
                workspace_id: workspace.workspace_id.clone(),
                workspace_head_ref: workspace.head_snapshot_ref.clone(),
                attachment_path: attachment.path.clone(),
            }
        }
        ResolvedWorkspaceAttachmentTarget::Unavailable { .. } => return Ok(None),
    };

    Ok(Some(SkillCatalogRoot {
        root_id: spec.root_id,
        root_path,
        source,
        trust: spec.trust,
        scope: spec.scope,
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

    use harness::{WorkspaceAccess, storage::InMemoryBlobStore};
    use vfs::{
        CreateInlineSnapshotRequest, CreateVfsWorkspaceRecord, InMemoryWorkspaceStore, InlineFile,
        ResolvedWorkspaceAttachment, ResolvedWorkspaceAttachmentTarget, RevisionAuthor,
        create_inline_snapshot,
    };

    use super::*;
    use crate::skills::{SkillLocation, build_skill_catalog};

    #[tokio::test]
    async fn resolves_workspace_subpath_root_with_observed_head() {
        let blobs = Arc::new(InMemoryBlobStore::new());
        let workspace_store = Arc::new(InMemoryWorkspaceStore::default());
        let snapshot = create_inline_snapshot(
            blobs.as_ref(),
            None,
            CreateInlineSnapshotRequest::new(vec![skill_file(
                ".lightspeed/skills/review/SKILL.md",
                "review",
                "Use when reviewing workspace skills.",
            )]),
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

        let resolved = resolve_attached_vfs_skill_roots(
            blobs.clone(),
            workspace_store,
            attachments,
            vec![VfsSkillRootSpec::new(
                "project",
                VfsPath::parse("/workspace/.lightspeed/skills").unwrap(),
                SkillTrustLevel::Project,
                SkillScope::Global,
            )],
        )
        .await
        .expect("resolve roots");

        assert!(matches!(
            &resolved.roots()[0].source,
            SkillCatalogRootSource::AttachedWorkspace {
                workspace_id: resolved_workspace_id,
                workspace_head_ref,
                attachment_path,
            } if resolved_workspace_id == &workspace_id
                && workspace_head_ref == &snapshot.snapshot_ref
                && attachment_path.as_str() == "/workspace"
        ));

        let inputs = resolved.inputs();
        let build = build_skill_catalog(blobs.as_ref(), None, &inputs)
            .await
            .expect("build catalog");

        assert_eq!(build.catalog.skills.len(), 1);
        assert!(matches!(
            &build.catalog.skills[0].location,
            SkillLocation::AttachedWorkspace {
                workspace_id: resolved_workspace_id,
                source_attachment_path,
                skill_doc_path,
                ..
            } if resolved_workspace_id == &workspace_id
                && source_attachment_path.as_str() == "/workspace"
                && skill_doc_path.as_str() == "/workspace/.lightspeed/skills/review/SKILL.md"
        ));
    }

    #[tokio::test]
    async fn rejects_unattached_skill_root() {
        let blobs = Arc::new(InMemoryBlobStore::new());
        let workspace_store = Arc::new(InMemoryWorkspaceStore::default());

        let result = resolve_attached_vfs_skill_roots(
            blobs,
            workspace_store,
            Vec::new(),
            vec![VfsSkillRootSpec::new(
                "system",
                VfsPath::parse("/skills/system").unwrap(),
                SkillTrustLevel::System,
                SkillScope::Global,
            )],
        )
        .await;

        assert_eq!(
            result.err(),
            Some(SkillVfsRootError::UnattachedRoot {
                root_id: "system".to_owned(),
                root_path: VfsPath::parse("/skills/system").unwrap(),
            })
        );
    }

    #[tokio::test]
    async fn unavailable_attachment_becomes_a_source_warning_without_a_root() {
        let resolved = resolve_attached_vfs_skill_roots(
            Arc::new(InMemoryBlobStore::new()),
            Arc::new(InMemoryWorkspaceStore::default()),
            vec![resolved_attachment(
                "/skills/system",
                ResolvedWorkspaceAttachmentTarget::Unavailable {
                    workspace_id: "deleted".to_owned(),
                    reason: "workspace was deleted".to_owned(),
                },
                WorkspaceAccess::Edit,
            )],
            vec![VfsSkillRootSpec::new(
                "system",
                VfsPath::parse("/skills/system").unwrap(),
                SkillTrustLevel::System,
                SkillScope::Global,
            )],
        )
        .await
        .expect("unavailable attachments degrade per source");

        assert!(resolved.roots().is_empty());
        assert!(matches!(
            resolved.warnings(),
            [SkillLoadWarning {
                kind: SkillLoadWarningKind::UnavailableWorkspaceAttachment { reason },
                ..
            }] if reason == "workspace was deleted"
        ));
    }

    #[test]
    fn skill_roots_cover_every_attached_workspace() {
        let attachments = ["/notes", "/docs"].map(|path| {
            resolved_attachment(
                path,
                ResolvedWorkspaceAttachmentTarget::Unavailable {
                    workspace_id: "any".to_owned(),
                    reason: "deleted".to_owned(),
                },
                WorkspaceAccess::Read,
            )
        });
        assert_eq!(
            workspace_skill_root_specs(&attachments)
                .iter()
                .map(|root| root.root_path.as_str())
                .collect::<Vec<_>>(),
            [
                "/notes/.agents/skills",
                "/notes/.lightspeed/skills",
                "/docs/.agents/skills",
                "/docs/.lightspeed/skills",
            ]
        );
        assert!(workspace_skill_root_specs(&[]).is_empty());
    }

    fn skill_file(path: &str, name: &str, description: &str) -> InlineFile {
        InlineFile::new(
            path,
            format!("---\nname: {name}\ndescription: {description}\n---\n\nBody\n").into_bytes(),
        )
        .unwrap()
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
}
