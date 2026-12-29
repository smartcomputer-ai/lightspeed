use std::{collections::BTreeMap, sync::Mutex};

use async_trait::async_trait;

use crate::catalog::{
    CommitWorkspace, CreateVfsWorkspaceRecord, RevisionKind, VfsCatalogError, VfsWorkspaceId,
    VfsWorkspaceRecord, VfsWorkspaceRevision, VfsWorkspaceStore,
};

/// In-memory workspace store for local runners and tests.
#[derive(Default)]
pub struct InMemoryWorkspaceStore {
    workspaces: Mutex<BTreeMap<VfsWorkspaceId, Workspace>>,
}

struct Workspace {
    record: VfsWorkspaceRecord,
    revisions: BTreeMap<u64, VfsWorkspaceRevision>,
}

impl InMemoryWorkspaceStore {
    pub fn new() -> Self {
        Self::default()
    }

    fn with<T>(
        &self,
        workspace_id: &VfsWorkspaceId,
        use_workspace: impl FnOnce(&mut Workspace) -> Result<T, VfsCatalogError>,
    ) -> Result<T, VfsCatalogError> {
        let mut workspaces = self.workspaces.lock().expect("workspace store poisoned");
        use_workspace(
            workspaces
                .get_mut(workspace_id)
                .ok_or_else(|| not_found("workspace", workspace_id))?,
        )
    }
}

fn not_found(kind: &'static str, id: impl ToString) -> VfsCatalogError {
    VfsCatalogError::NotFound {
        kind,
        id: id.to_string(),
    }
}

#[async_trait]
impl VfsWorkspaceStore for InMemoryWorkspaceStore {
    async fn create_workspace(
        &self,
        record: CreateVfsWorkspaceRecord,
    ) -> Result<VfsWorkspaceRecord, VfsCatalogError> {
        let mut workspaces = self.workspaces.lock().expect("workspace store poisoned");
        if workspaces.contains_key(&record.workspace_id) {
            return Err(VfsCatalogError::AlreadyExists {
                kind: "workspace",
                id: record.workspace_id.to_string(),
            });
        }
        let first = VfsWorkspaceRevision {
            revision: 0,
            snapshot_ref: record.head_snapshot_ref.clone(),
            totals: record.head_totals,
            created_at_ms: record.created_at_ms,
            kind: RevisionKind::Change,
            author: record.author,
            source_revision: None,
        };
        let record = VfsWorkspaceRecord {
            workspace_id: record.workspace_id,
            display_name: record.display_name,
            base_snapshot_ref: record.base_snapshot_ref,
            head_snapshot_ref: record.head_snapshot_ref,
            head_totals: record.head_totals,
            revision: 0,
            created_at_ms: record.created_at_ms,
            updated_at_ms: record.created_at_ms,
        };
        workspaces.insert(
            record.workspace_id.clone(),
            Workspace {
                record: record.clone(),
                revisions: BTreeMap::from([(0, first)]),
            },
        );
        Ok(record)
    }

    async fn read_workspace(
        &self,
        workspace_id: &VfsWorkspaceId,
    ) -> Result<VfsWorkspaceRecord, VfsCatalogError> {
        self.with(workspace_id, |workspace| Ok(workspace.record.clone()))
    }

    async fn list_workspaces(&self) -> Result<Vec<VfsWorkspaceRecord>, VfsCatalogError> {
        let workspaces = self.workspaces.lock().expect("workspace store poisoned");
        let mut records: Vec<_> = workspaces
            .values()
            .map(|workspace| workspace.record.clone())
            .collect();
        records.sort_by_key(|record| std::cmp::Reverse(record.updated_at_ms));
        Ok(records)
    }

    async fn commit_workspace(
        &self,
        request: CommitWorkspace,
    ) -> Result<VfsWorkspaceRecord, VfsCatalogError> {
        request.validate()?;
        self.with(&request.workspace_id.clone(), |workspace| {
            let actual_revision = workspace.record.revision;
            if let Some(expected_revision) = request.expected_revision
                && expected_revision != actual_revision
            {
                return Err(VfsCatalogError::RevisionConflict {
                    workspace_id: request.workspace_id,
                    expected_revision,
                    actual_revision,
                });
            }
            let head = workspace.record.head_snapshot_ref.clone();
            let revisions = request.new_revisions(&head);
            if revisions.is_empty() && request.display_name.is_none() {
                return Ok(workspace.record.clone());
            }
            for new in revisions {
                let record = &mut workspace.record;
                record.revision += 1;
                record.head_snapshot_ref = new.snapshot_ref.clone();
                record.head_totals = new.totals;
                workspace.revisions.insert(
                    record.revision,
                    VfsWorkspaceRevision {
                        revision: record.revision,
                        snapshot_ref: new.snapshot_ref.clone(),
                        totals: new.totals,
                        created_at_ms: request.updated_at_ms,
                        kind: new.kind,
                        author: new.author.clone(),
                        source_revision: new.source_revision,
                    },
                );
            }
            if request.display_name.is_some() {
                workspace.record.display_name = request.display_name;
            }
            workspace.record.updated_at_ms = request.updated_at_ms;
            Ok(workspace.record.clone())
        })
    }

    async fn list_revisions(
        &self,
        workspace_id: &VfsWorkspaceId,
        before: Option<u64>,
        limit: usize,
    ) -> Result<Vec<VfsWorkspaceRevision>, VfsCatalogError> {
        self.with(workspace_id, |workspace| {
            Ok(workspace
                .revisions
                .range(..before.unwrap_or(u64::MAX))
                .rev()
                .take(limit)
                .map(|(_, revision)| revision.clone())
                .collect())
        })
    }

    async fn read_revision(
        &self,
        workspace_id: &VfsWorkspaceId,
        revision: u64,
    ) -> Result<VfsWorkspaceRevision, VfsCatalogError> {
        self.with(workspace_id, |workspace| {
            workspace.revisions.get(&revision).cloned().ok_or_else(|| {
                not_found(
                    "workspace revision",
                    format!("{workspace_id} revision {revision}"),
                )
            })
        })
    }

    async fn delete_workspace(
        &self,
        workspace_id: &VfsWorkspaceId,
    ) -> Result<VfsWorkspaceRecord, VfsCatalogError> {
        self.workspaces
            .lock()
            .expect("workspace store poisoned")
            .remove(workspace_id)
            .map(|workspace| workspace.record)
            .ok_or_else(|| not_found("workspace", workspace_id))
    }
}

#[cfg(test)]
mod tests {
    use harness::BlobRef;

    use super::*;
    use crate::{EditedTree, NewRevision, RevisionAuthor, VfsTotals};

    fn tree(name: &str) -> EditedTree {
        EditedTree {
            snapshot_ref: BlobRef::from_bytes(name.as_bytes()),
            totals: VfsTotals::default(),
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_commit_adds_all_revisions_or_none() {
        let store = InMemoryWorkspaceStore::new();
        let id = VfsWorkspaceId::new("workspace");
        store
            .create_workspace(CreateVfsWorkspaceRecord {
                workspace_id: id.clone(),
                display_name: None,
                base_snapshot_ref: None,
                head_snapshot_ref: tree("first").snapshot_ref,
                head_totals: VfsTotals::default(),
                author: RevisionAuthor::System,
                created_at_ms: 1,
            })
            .await
            .unwrap();
        let mut kept = NewRevision::change(tree("kept"), RevisionAuthor::System);
        kept.kind = RevisionKind::KeptVersion;
        let mut request = CommitWorkspace {
            workspace_id: id.clone(),
            expected_revision: Some(0),
            display_name: None,
            revisions: vec![
                kept,
                NewRevision::change(tree("result"), RevisionAuthor::System),
            ],
            updated_at_ms: 2,
        };
        let head = store.commit_workspace(request.clone()).await.unwrap();
        assert_eq!(head.revision, 2);
        assert_eq!(head.head_snapshot_ref, tree("result").snapshot_ref);

        assert!(matches!(
            store.commit_workspace(request.clone()).await,
            Err(VfsCatalogError::RevisionConflict {
                actual_revision: 2,
                ..
            })
        ));

        // A change to the state that is there already, with and without a name.
        let mut renamed = request.clone();
        renamed.expected_revision = Some(2);
        renamed.updated_at_ms = 3;
        renamed.revisions.remove(0);
        let same = store.commit_workspace(renamed.clone()).await.unwrap();
        assert_eq!((same.revision, same.updated_at_ms), (2, 2));
        renamed.display_name = Some("Docs".into());
        let named = store.commit_workspace(renamed).await.unwrap();
        assert_eq!((named.revision, named.updated_at_ms), (2, 3));
        assert_eq!(named.display_name.as_deref(), Some("Docs"));
        // After a kept version the same state is a change again.
        let mut kept_first = request.clone();
        kept_first.expected_revision = Some(2);
        assert_eq!(kept_first.new_revisions(&named.head_snapshot_ref).len(), 2);

        request.revisions.clear();
        assert!(matches!(
            store.commit_workspace(request).await,
            Err(VfsCatalogError::InvalidInput { .. })
        ));

        let numbers = |revisions: Vec<VfsWorkspaceRevision>| {
            revisions
                .into_iter()
                .map(|revision| revision.revision)
                .collect::<Vec<_>>()
        };
        let newest = store.list_revisions(&id, None, 2).await.unwrap();
        assert_eq!(numbers(newest), [2, 1]);
        let older = store.list_revisions(&id, Some(1), 2).await.unwrap();
        assert_eq!(numbers(older), [0]);
        assert_eq!(
            store.read_revision(&id, 1).await.unwrap().kind,
            RevisionKind::KeptVersion
        );
        assert!(matches!(
            store.read_revision(&id, 3).await,
            Err(VfsCatalogError::NotFound { .. })
        ));
    }
}
