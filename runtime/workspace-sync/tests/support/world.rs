use std::{collections::BTreeMap, future::Future, pin::pin, sync::Arc, task::Poll};

use environment_protocol::{
    data::{
        folder::{FolderAccess, FolderLimits, FolderPath},
        fs::TreeContent,
    },
    paths::{ContentDigest, TreePath},
};
use harness::{
    BlobRef,
    storage::{BlobStore as _, InMemoryBlobStore},
};
use tokio_util::sync::CancellationToken;
use vfs::{
    CommitWorkspace, CreateVfsWorkspaceRecord, InMemoryWorkspaceStore, NewRevision, RevisionAuthor,
    RevisionKind, TreeEdit, TreeEntry, VfsFile, VfsPath, VfsTotals, VfsWorkspaceId,
    VfsWorkspaceRecord, VfsWorkspaceRevision, VfsWorkspaceStore as _, edit_tree, list_tree,
    lookup_tree_path,
};
use workspace_sync::{
    FolderRemote, FolderTarget, SyncError, SyncFailure, SyncOutcome, Synced, WorkspaceSync,
    connect_folder,
};

pub type Tree = BTreeMap<String, TreeContent>;

/// A workspace that people change directly.
pub struct Workspace {
    pub blobs: Arc<InMemoryBlobStore>,
    pub store: Arc<InMemoryWorkspaceStore>,
    pub id: VfsWorkspaceId,
}

/// What the database knows about one connected folder.
pub struct Connection {
    pub target: FolderTarget,
    pub synced: Option<Synced>,
    pub epoch: u64,
}

fn person() -> RevisionAuthor {
    RevisionAuthor::Principal {
        id: "person".to_owned(),
    }
}

impl Workspace {
    pub async fn new() -> Self {
        let blobs = Arc::new(InMemoryBlobStore::new());
        let store = Arc::new(InMemoryWorkspaceStore::new());
        let id = VfsWorkspaceId::new("workspace");
        let empty = edit_tree(&*blobs, Some(&*blobs), None, Vec::new())
            .await
            .unwrap();
        store
            .create_workspace(CreateVfsWorkspaceRecord {
                workspace_id: id.clone(),
                display_name: None,
                base_snapshot_ref: None,
                head_snapshot_ref: empty.snapshot_ref,
                head_totals: VfsTotals::default(),
                author: RevisionAuthor::System,
                created_at_ms: 0,
            })
            .await
            .unwrap();
        Self { blobs, store, id }
    }

    pub fn sync(&self) -> WorkspaceSync {
        WorkspaceSync::new(
            self.blobs.clone(),
            Some(self.blobs.clone()),
            self.store.clone(),
        )
    }

    pub async fn head(&self) -> VfsWorkspaceRecord {
        self.store.read_workspace(&self.id).await.unwrap()
    }

    /// Edits of a person. `None` removes.
    pub async fn edit(&self, edits: Vec<(&str, Option<TreeEntry>)>) {
        let head = self.head().await;
        let edits = edits
            .into_iter()
            .map(|(path, entry)| TreeEdit {
                path: VfsPath::parse(path).unwrap(),
                entry,
            })
            .collect();
        let tree = edit_tree(
            &*self.blobs,
            Some(&*self.blobs),
            Some(&head.head_snapshot_ref),
            edits,
        )
        .await
        .unwrap();
        if tree.snapshot_ref == head.head_snapshot_ref {
            return;
        }
        self.store
            .commit_workspace(CommitWorkspace {
                workspace_id: self.id.clone(),
                expected_revision: Some(head.revision),
                display_name: None,
                revisions: vec![NewRevision::change(tree, person())],
                updated_at_ms: 0,
            })
            .await
            .unwrap();
    }

    pub async fn file(&self, content: &[u8]) -> TreeEntry {
        let blob_ref = self.blobs.put_bytes(content.to_vec()).await.unwrap();
        TreeEntry::File(VfsFile {
            blob_ref,
            size_bytes: content.len() as u64,
            media_type: None,
            executable: false,
        })
    }

    /// A file whose content is stored already.
    pub fn file_of(&self, content: &TreeContent) -> TreeEntry {
        let TreeContent::File {
            size_bytes,
            executable,
            digest: Some(digest),
        } = content
        else {
            panic!("{content:?} is not a file");
        };
        TreeEntry::File(VfsFile {
            blob_ref: BlobRef::parse(digest.to_string()).unwrap(),
            size_bytes: *size_bytes,
            media_type: None,
            executable: *executable,
        })
    }

    pub async fn write(&self, path: &str, content: &[u8]) {
        let file = self.file(content).await;
        self.edit(vec![(path, Some(file))]).await;
    }

    /// An earlier state becomes the newest one again.
    pub async fn restore(&self, earlier: &VfsWorkspaceRevision) {
        let head = self.head().await;
        if head.head_snapshot_ref == earlier.snapshot_ref {
            return;
        }
        self.store
            .commit_workspace(CommitWorkspace {
                workspace_id: self.id.clone(),
                expected_revision: Some(head.revision),
                display_name: None,
                revisions: vec![NewRevision {
                    snapshot_ref: earlier.snapshot_ref.clone(),
                    totals: earlier.totals,
                    kind: RevisionKind::Restore,
                    author: person(),
                    source_revision: Some(earlier.revision),
                }],
                updated_at_ms: 0,
            })
            .await
            .unwrap();
    }

    pub async fn remove(&self, path: &str) {
        self.edit(vec![(path, None)]).await;
    }

    pub async fn tree(&self) -> Tree {
        self.tree_at(&self.head().await.head_snapshot_ref).await
    }

    pub async fn tree_at(&self, tree: &BlobRef) -> Tree {
        list_tree(&*self.blobs, tree)
            .await
            .unwrap()
            .into_iter()
            .map(|(path, entry)| {
                let content = match entry {
                    TreeEntry::Directory => TreeContent::Directory {},
                    TreeEntry::File(file) => TreeContent::File {
                        size_bytes: file.size_bytes,
                        executable: file.executable,
                        digest: Some(ContentDigest::parse(file.blob_ref.as_str()).unwrap()),
                    },
                };
                (path.as_str()[1..].to_owned(), content)
            })
            .collect()
    }

    /// The content of a file in the head, or in an earlier revision.
    pub async fn read(&self, path: &str) -> Option<Vec<u8>> {
        self.read_at(self.head().await.revision, path).await
    }

    pub async fn read_at(&self, revision: u64, path: &str) -> Option<Vec<u8>> {
        let revision = self.store.read_revision(&self.id, revision).await.unwrap();
        let path = VfsPath::parse(path).unwrap();
        let entry = lookup_tree_path(&*self.blobs, &revision.snapshot_ref, &path)
            .await
            .ok()?;
        let file = entry.file()?;
        Some(self.blobs.read_bytes(&file.blob_ref).await.unwrap())
    }

    /// The oldest first.
    pub async fn revisions(&self) -> Vec<VfsWorkspaceRevision> {
        let mut revisions = self
            .store
            .list_revisions(&self.id, None, usize::MAX)
            .await
            .unwrap();
        revisions.reverse();
        revisions
    }

    pub async fn kept_versions(&self) -> Vec<VfsWorkspaceRevision> {
        let mut revisions = self.revisions().await;
        revisions.retain(|revision| revision.kind == RevisionKind::KeptVersion);
        revisions
    }
}

impl Connection {
    pub fn new(environment: &str, access: FolderAccess) -> Self {
        Self {
            target: FolderTarget {
                folder_id: "folder".to_owned(),
                connection: 1,
                path: FolderPath::Relative {
                    path: TreePath::new("folder").unwrap(),
                },
                access,
                patterns: Vec::new(),
                limits: FolderLimits {
                    max_entries: 200_000,
                    max_new_files: 100_000,
                    max_new_bytes: 1 << 40,
                    max_file_bytes: 1 << 40,
                },
                max_files: 100_000,
                workspace_id: VfsWorkspaceId::new("workspace"),
                environment_id: environment.to_owned(),
            },
            synced: None,
            epoch: 0,
        }
    }

    pub async fn connect(&self, remote: &dyn FolderRemote) {
        connect_folder(remote, &self.target).await.unwrap();
    }

    pub async fn sync(
        &mut self,
        workspace: &Workspace,
        remote: &dyn FolderRemote,
    ) -> Result<SyncOutcome, SyncError> {
        self.sync_with(workspace.sync(), remote).await
    }

    /// Also with files that change too often.
    pub async fn sync_all(
        &mut self,
        workspace: &Workspace,
        remote: &dyn FolderRemote,
    ) -> Result<SyncOutcome, SyncError> {
        self.sync_with(workspace.sync().saving_all(), remote).await
    }

    pub async fn sync_with(
        &mut self,
        sync: WorkspaceSync,
        remote: &dyn FolderRemote,
    ) -> Result<SyncOutcome, SyncError> {
        self.epoch += 1;
        let result = sync
            .sync_folder(
                remote,
                &self.target,
                self.synced.as_ref(),
                self.epoch,
                &CancellationToken::new(),
            )
            .await;
        match result {
            Err(error) if error.failure == SyncFailure::FolderIsFresh => {
                self.synced = None;
                Box::pin(self.sync_with(sync, remote)).await
            }
            Ok(outcome) => {
                self.synced = Some(outcome.synced.clone());
                Ok(outcome)
            }
            failed => failed,
        }
    }
}

/// Drop a future after so many polls, as if its process had been killed.
pub async fn killed_after<T>(polls: usize, future: impl Future<Output = T>) -> Option<T> {
    let mut future = pin!(future);
    let mut left = polls;
    std::future::poll_fn(move |context| {
        if left == 0 {
            return Poll::Ready(None);
        }
        left -= 1;
        future.as_mut().poll(context).map(Some)
    })
    .await
}
