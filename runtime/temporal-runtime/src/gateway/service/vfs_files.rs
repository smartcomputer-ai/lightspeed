//! Changes to single files of a workspace.

use std::collections::BTreeMap;

use harness::storage::BlobGraphStore;
use vfs::{TreeEdit, TreeEditor, TreeEntry, VfsError, VfsFile, VfsPath};

use super::*;

/// Attempts before a busy workspace is reported as a conflict.
const COMMIT_ATTEMPTS: usize = 10;
/// Conflicts that an error names.
const MAX_REPORTED_CONFLICTS: usize = 100;

/// A change with everything in it checked that doesn't depend on the workspace.
struct Change {
    path: VfsPath,
    expected: Option<VfsWorkspaceEntryState>,
    action: Action,
}

enum Action {
    Put {
        blob_ref: BlobRef,
        size_bytes: u64,
        executable: Option<bool>,
        media_type: Option<String>,
    },
    CreateDirectory,
    Remove,
    Move {
        to: VfsPath,
    },
}

/// Apply all changes as one revision, or none of them. If another commit comes
/// first, the changes are judged again on its result, so only somebody who
/// changed the same files gets in the way.
pub(super) async fn update_workspace_files<B: BlobStore + ?Sized>(
    blobs: &B,
    blob_graph: Option<&dyn BlobGraphStore>,
    workspaces: &dyn VfsWorkspaceStore,
    author: vfs::RevisionAuthor,
    params: VfsWorkspaceFilesUpdateParams,
) -> Result<VfsWorkspaceRecord, AgentApiError> {
    let workspace_id = parse_vfs_workspace_id(params.workspace_id)?;
    let changes = checked_changes(blobs, params.changes).await?;
    for _ in 0..COMMIT_ATTEMPTS {
        let head = workspaces
            .read_workspace(&workspace_id)
            .await
            .map_err(map_vfs_catalog_error)?;
        if let Some(expected_revision) = params.expected_revision
            && expected_revision != head.revision
        {
            return Err(map_vfs_catalog_error(VfsCatalogError::RevisionConflict {
                workspace_id,
                expected_revision,
                actual_revision: head.revision,
            }));
        }
        let mut editor = TreeEditor::open(blobs, Some(&head.head_snapshot_ref))
            .await
            .map_err(map_vfs_read_error)?;
        let conflicts = apply_changes(&mut editor, &changes)
            .await
            .map_err(map_vfs_commit_error)?;
        if !conflicts.is_empty() {
            return Err(conflict_error(conflicts));
        }
        let tree = editor
            .store(blob_graph)
            .await
            .map_err(map_vfs_commit_error)?;
        if tree.snapshot_ref == head.head_snapshot_ref {
            return Ok(head);
        }
        let committed = workspaces
            .commit_workspace(CommitWorkspace {
                workspace_id: workspace_id.clone(),
                expected_revision: Some(head.revision),
                display_name: None,
                revisions: vec![vfs::NewRevision::change(tree, author.clone())],
                updated_at_ms: now_ms()?,
            })
            .await;
        match committed {
            Err(VfsCatalogError::RevisionConflict { .. }) if params.expected_revision.is_none() => {
            }
            result => return result.map_err(map_vfs_catalog_error),
        }
    }
    Err(AgentApiError::conflict(format!(
        "workspace {workspace_id} is changing all the time, try again"
    )))
}

async fn checked_changes<B: BlobStore + ?Sized>(
    blobs: &B,
    changes: Vec<VfsWorkspaceFileChange>,
) -> Result<Vec<Change>, AgentApiError> {
    if changes.is_empty() {
        return Err(AgentApiError::invalid_request("changes must not be empty"));
    }
    // The files are about to be used, so they are admitted again: one store call
    // checks that each exists, renews its grace and knows its size.
    let mut contents = BTreeMap::new();
    for change in &changes {
        if let VfsWorkspaceFileChange::Put { blob_ref, .. } = change {
            contents.insert(parse_blob_ref(blob_ref)?, 0);
        }
    }
    let refs: Vec<BlobRef> = contents.keys().cloned().collect();
    let sizes = blobs
        .retain_blobs(&refs)
        .await
        .map_err(map_vfs_manifest_blob_error)?;
    contents.extend(refs.into_iter().zip(sizes));

    changes
        .into_iter()
        .map(|change| {
            Ok(match change {
                VfsWorkspaceFileChange::Put {
                    path,
                    blob_ref,
                    executable,
                    media_type,
                    expected,
                } => {
                    let blob_ref = parse_blob_ref(&blob_ref)?;
                    let size_bytes = contents.get(&blob_ref).copied().unwrap_or_default();
                    Change {
                        path: entry_path(&path)?,
                        expected: checked_state(expected)?,
                        action: Action::Put {
                            blob_ref,
                            size_bytes,
                            executable,
                            media_type,
                        },
                    }
                }
                VfsWorkspaceFileChange::CreateDirectory { path } => Change {
                    path: entry_path(&path)?,
                    expected: None,
                    action: Action::CreateDirectory,
                },
                VfsWorkspaceFileChange::Remove { path, expected } => Change {
                    path: entry_path(&path)?,
                    expected: checked_state(expected)?,
                    action: Action::Remove,
                },
                VfsWorkspaceFileChange::Move {
                    path,
                    new_path,
                    expected,
                } => {
                    let path = entry_path(&path)?;
                    let to = entry_path(&new_path)?;
                    if to != path && to.starts_with(&path) {
                        return Err(AgentApiError::invalid_request(format!(
                            "{path} cannot be moved into itself"
                        )));
                    }
                    Change {
                        path,
                        expected: checked_state(expected)?,
                        action: Action::Move { to },
                    }
                }
            })
        })
        .collect()
}

fn entry_path(path: &str) -> Result<VfsPath, AgentApiError> {
    if !path.starts_with('/') {
        return Err(AgentApiError::invalid_request(format!(
            "path must be absolute: {path:?}"
        )));
    }
    let path =
        VfsPath::parse(path).map_err(|error| AgentApiError::invalid_request(error.to_string()))?;
    if path.is_root() {
        return Err(AgentApiError::invalid_request(
            "the root of a workspace cannot be changed itself",
        ));
    }
    Ok(path)
}

/// A ref that no file can have would otherwise look like somebody's change.
fn checked_state(
    state: Option<VfsWorkspaceEntryState>,
) -> Result<Option<VfsWorkspaceEntryState>, AgentApiError> {
    if let Some(VfsWorkspaceEntryState::File { blob_ref }) = &state {
        parse_blob_ref(blob_ref)?;
    }
    Ok(state)
}

/// Apply every change that can be, and return where something else is than the
/// others need.
async fn apply_changes<B: BlobStore + ?Sized>(
    editor: &mut TreeEditor<'_, B>,
    changes: &[Change],
) -> Result<Vec<VfsWorkspaceFileConflict>, VfsError> {
    editor
        .prepare(changes.iter().flat_map(|change| {
            let to = match &change.action {
                Action::Move { to } => Some(to),
                _ => None,
            };
            [Some(&change.path), to].into_iter().flatten()
        }))
        .await?;
    let mut conflicts = Vec::new();
    for change in changes {
        if let Some(conflict) = apply_change(editor, change).await? {
            conflicts.push(conflict);
        }
    }
    Ok(conflicts)
}

async fn apply_change<B: BlobStore + ?Sized>(
    editor: &mut TreeEditor<'_, B>,
    change: &Change,
) -> Result<Option<VfsWorkspaceFileConflict>, VfsError> {
    let path = &change.path;
    let found = editor.entry(path).await?;
    let conflict = |path: &VfsPath, found: Option<&TreeEntry>| {
        Ok(Some(VfsWorkspaceFileConflict {
            path: path.to_string(),
            found: state_of(found),
        }))
    };
    if let Some(expected) = &change.expected
        && *expected != state_of(found.as_ref())
    {
        return conflict(path, found.as_ref());
    }
    match &change.action {
        Action::Put {
            blob_ref,
            size_bytes,
            executable,
            media_type,
        } => {
            let current = match &found {
                Some(TreeEntry::Directory) => return conflict(path, found.as_ref()),
                Some(TreeEntry::File(file)) => Some(file),
                None => None,
            };
            if let Some((above, file)) = file_above(editor, path).await? {
                return conflict(&above, Some(&file));
            }
            if current.is_none() {
                vfs::check_new_path(path)?;
            }
            let file = VfsFile {
                blob_ref: blob_ref.clone(),
                size_bytes: *size_bytes,
                media_type: media_type
                    .clone()
                    .or_else(|| current.and_then(|file| file.media_type.clone())),
                executable: executable
                    .unwrap_or_else(|| current.is_some_and(|file| file.executable)),
            };
            editor.apply(TreeEdit::file(path.clone(), file)).await?;
        }
        Action::CreateDirectory => {
            if matches!(found, Some(TreeEntry::File(_))) {
                return conflict(path, found.as_ref());
            }
            if let Some((above, file)) = file_above(editor, path).await? {
                return conflict(&above, Some(&file));
            }
            if found.is_none() {
                vfs::check_new_path(path)?;
            }
            editor.apply(TreeEdit::directory(path.clone())).await?;
        }
        Action::Remove => editor.apply(TreeEdit::remove(path.clone())).await?,
        Action::Move { to } => {
            if found.is_none() {
                return conflict(path, None);
            }
            if to == path {
                return Ok(None);
            }
            let in_the_way = editor.entry(to).await?;
            if in_the_way.is_some() {
                return conflict(to, in_the_way.as_ref());
            }
            if let Some((above, file)) = file_above(editor, to).await? {
                return conflict(&above, Some(&file));
            }
            editor.check_move(path, to).await?;
            editor.move_entry(path, to).await?;
        }
    }
    Ok(None)
}

/// A file where `path` needs a directory.
async fn file_above<B: BlobStore + ?Sized>(
    editor: &mut TreeEditor<'_, B>,
    path: &VfsPath,
) -> Result<Option<(VfsPath, TreeEntry)>, VfsError> {
    let mut folder = path.parent();
    while let Some(above) = folder.filter(|folder| !folder.is_root()) {
        match editor.entry(&above).await? {
            Some(TreeEntry::Directory) => return Ok(None),
            Some(file) => return Ok(Some((above, file))),
            None => folder = above.parent(),
        }
    }
    Ok(None)
}

fn state_of(entry: Option<&TreeEntry>) -> VfsWorkspaceEntryState {
    match entry {
        Some(TreeEntry::File(file)) => VfsWorkspaceEntryState::File {
            blob_ref: file.blob_ref.as_str().to_owned(),
        },
        Some(TreeEntry::Directory) => VfsWorkspaceEntryState::Directory,
        None => VfsWorkspaceEntryState::Nothing,
    }
}

fn conflict_error(mut conflicts: Vec<VfsWorkspaceFileConflict>) -> AgentApiError {
    let count = conflicts.len();
    let first = conflicts
        .first()
        .map(|conflict| conflict.path.as_str())
        .unwrap_or_default();
    let message = match count {
        1 => format!("{first} is not what you expect, nothing was changed"),
        _ => format!(
            "{first} and {} more are not what you expect, nothing was changed",
            count - 1
        ),
    };
    let mut error = AgentApiError::conflict(message);
    conflicts.truncate(MAX_REPORTED_CONFLICTS);
    error.file_conflicts = Some(conflicts);
    error
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use harness::storage::InMemoryBlobStore;
    use serde_json::{Value, json};
    use vfs::{InMemoryWorkspaceStore, VfsWorkspaceRevision};

    use super::*;

    /// Lets somebody else commit right before each of the next commits.
    #[derive(Default)]
    struct BusyStore {
        inner: InMemoryWorkspaceStore,
        rivals: Mutex<Vec<CommitWorkspace>>,
    }

    #[async_trait]
    impl VfsWorkspaceStore for BusyStore {
        async fn create_workspace(
            &self,
            record: CreateVfsWorkspaceRecord,
        ) -> Result<VfsWorkspaceRecord, VfsCatalogError> {
            self.inner.create_workspace(record).await
        }

        async fn read_workspace(
            &self,
            workspace_id: &VfsWorkspaceId,
        ) -> Result<VfsWorkspaceRecord, VfsCatalogError> {
            self.inner.read_workspace(workspace_id).await
        }

        async fn list_workspaces(&self) -> Result<Vec<VfsWorkspaceRecord>, VfsCatalogError> {
            self.inner.list_workspaces().await
        }

        async fn commit_workspace(
            &self,
            request: CommitWorkspace,
        ) -> Result<VfsWorkspaceRecord, VfsCatalogError> {
            let rival = self.rivals.lock().unwrap().pop();
            if let Some(rival) = rival {
                self.inner.commit_workspace(rival).await?;
            }
            self.inner.commit_workspace(request).await
        }

        async fn list_revisions(
            &self,
            workspace_id: &VfsWorkspaceId,
            before: Option<u64>,
            limit: usize,
        ) -> Result<Vec<VfsWorkspaceRevision>, VfsCatalogError> {
            self.inner.list_revisions(workspace_id, before, limit).await
        }

        async fn read_revision(
            &self,
            workspace_id: &VfsWorkspaceId,
            revision: u64,
        ) -> Result<VfsWorkspaceRevision, VfsCatalogError> {
            self.inner.read_revision(workspace_id, revision).await
        }

        async fn delete_workspace(
            &self,
            workspace_id: &VfsWorkspaceId,
        ) -> Result<VfsWorkspaceRecord, VfsCatalogError> {
            self.inner.delete_workspace(workspace_id).await
        }
    }

    struct Fixture {
        blobs: InMemoryBlobStore,
        workspaces: BusyStore,
    }

    fn sha(content: &str) -> String {
        BlobRef::from_bytes(content.as_bytes()).as_str().to_owned()
    }

    impl Fixture {
        async fn new(files: &[(&str, &str)]) -> Self {
            let blobs = InMemoryBlobStore::new();
            let files = files
                .iter()
                .map(|(path, content)| {
                    vfs::InlineFile::new(path, content.as_bytes().to_vec())
                        .unwrap()
                        .with_media_type("text/x")
                        .executable(true)
                })
                .collect();
            let tree = vfs::create_inline_snapshot(
                &blobs,
                None,
                vfs::CreateInlineSnapshotRequest::new(files),
            )
            .await
            .unwrap();
            let workspaces = BusyStore::default();
            workspaces
                .create_workspace(CreateVfsWorkspaceRecord {
                    workspace_id: VfsWorkspaceId::new("docs"),
                    display_name: None,
                    base_snapshot_ref: None,
                    head_snapshot_ref: tree.snapshot_ref,
                    head_totals: tree.totals,
                    author: vfs::RevisionAuthor::System,
                    created_at_ms: 1,
                })
                .await
                .unwrap();
            for content in ["new", "other", "one", "two"] {
                blobs.put_bytes(content.into()).await.unwrap();
            }
            Self { blobs, workspaces }
        }

        async fn update(&self, params: Value) -> Result<VfsWorkspaceRecord, AgentApiError> {
            let mut params = params;
            params["workspaceId"] = "docs".into();
            update_workspace_files(
                &self.blobs,
                None,
                &self.workspaces,
                vfs::RevisionAuthor::Principal { id: "ada".into() },
                serde_json::from_value(params).expect("valid params"),
            )
            .await
        }

        async fn conflicts(&self, changes: Value) -> Value {
            let before = self.files().await;
            let error = self
                .update(json!({ "changes": changes }))
                .await
                .expect_err("a conflict");
            assert_eq!(error.kind, AgentApiErrorKind::Conflict);
            assert_eq!(self.files().await, before, "nothing was changed");
            serde_json::to_value(error.file_conflicts.expect("named files")).unwrap()
        }

        /// Every path with its content, and `x` if it is executable.
        async fn files(&self) -> Vec<String> {
            let workspace = VfsWorkspaceId::new("docs");
            let head = self.workspaces.read_workspace(&workspace).await.unwrap();
            let mut files = Vec::new();
            for (path, entry) in vfs::list_tree(&self.blobs, &head.head_snapshot_ref)
                .await
                .unwrap()
            {
                files.push(match entry {
                    TreeEntry::Directory => format!("{path}/"),
                    TreeEntry::File(file) => {
                        let content = self.blobs.read_text(&file.blob_ref).await.unwrap();
                        assert_eq!(content.len() as u64, file.size_bytes);
                        let executable = if file.executable { " x" } else { "" };
                        format!("{path}={content}{executable}")
                    }
                });
            }
            files
        }

        /// Somebody else writes `content` to `path` during the next commit.
        async fn rival(&self, path: &str, content: &str) {
            let workspace_id = VfsWorkspaceId::new("docs");
            let head = self.workspaces.read_workspace(&workspace_id).await.unwrap();
            let file = VfsFile {
                blob_ref: BlobRef::from_bytes(content.as_bytes()),
                size_bytes: content.len() as u64,
                media_type: None,
                executable: false,
            };
            let edit = TreeEdit::file(VfsPath::parse(path).unwrap(), file);
            let tree = vfs::edit_tree(&self.blobs, None, Some(&head.head_snapshot_ref), vec![edit])
                .await
                .unwrap();
            self.workspaces
                .rivals
                .lock()
                .unwrap()
                .push(CommitWorkspace {
                    workspace_id,
                    expected_revision: None,
                    display_name: None,
                    revisions: vec![vfs::NewRevision::change(tree, vfs::RevisionAuthor::System)],
                    updated_at_ms: 2,
                });
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn several_changes_are_one_revision() {
        let fixture = Fixture::new(&[
            ("/a.txt", "one"),
            ("/old/deep/b", "two"),
            ("/gone/c", "one"),
        ])
        .await;
        let updated = fixture
            .update(json!({"expectedRevision": 0, "changes": [
                {"type": "put", "path": "/a.txt", "blobRef": sha("new"), "expected": {"type": "file", "blobRef": sha("one")}},
                {"type": "put", "path": "/x/y.txt", "blobRef": sha("other"), "expected": {"type": "nothing"}},
                {"type": "move", "path": "/old/deep", "newPath": "/moved", "expected": {"type": "directory"}},
                {"type": "put", "path": "/moved/b", "blobRef": sha("new"), "executable": false},
                {"type": "remove", "path": "/gone"},
                {"type": "remove", "path": "/never/was"},
                {"type": "createDirectory", "path": "/empty/inner"},
            ]}))
            .await
            .unwrap();
        assert_eq!(updated.revision, 1);
        assert_eq!(
            updated.head_totals,
            vfs::VfsTotals {
                files: 3,
                bytes: 11
            }
        );
        assert_eq!(
            fixture.files().await,
            [
                "/a.txt=new x",
                "/empty/",
                "/empty/inner/",
                "/moved/",
                "/moved/b=new",
                "/old/",
                "/x/",
                "/x/y.txt=other"
            ]
        );
        let revision = fixture
            .workspaces
            .read_revision(&updated.workspace_id, 1)
            .await
            .unwrap();
        assert_eq!(
            revision.author,
            vfs::RevisionAuthor::Principal { id: "ada".into() }
        );
        let (file, _) = vfs::read_tree_file(
            &fixture.blobs,
            &updated.head_snapshot_ref,
            &VfsPath::parse("/a.txt").unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(file.media_type.as_deref(), Some("text/x"));

        // Changes that lead to the same state are no revision.
        let same = fixture
            .update(json!({"changes": [
                {"type": "put", "path": "/a.txt", "blobRef": sha("new")},
                {"type": "createDirectory", "path": "/empty"},
                {"type": "move", "path": "/moved", "newPath": "/moved"},
            ]}))
            .await
            .unwrap();
        assert_eq!(same.revision, 1);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_conflict_names_every_file_and_changes_nothing() {
        let fixture = Fixture::new(&[("/a", "one"), ("/dir/b", "two")]).await;
        let conflicts = fixture
            .conflicts(json!([
                {"type": "put", "path": "/fine", "blobRef": sha("new")},
                {"type": "put", "path": "/a", "blobRef": sha("new"), "expected": {"type": "file", "blobRef": sha("other")}},
                {"type": "put", "path": "/a", "blobRef": sha("new"), "expected": {"type": "nothing"}},
                {"type": "remove", "path": "/gone", "expected": {"type": "file", "blobRef": sha("one")}},
                {"type": "remove", "path": "/dir", "expected": {"type": "file", "blobRef": sha("one")}},
            ]))
            .await;
        let one = json!({"type": "file", "blobRef": sha("one")});
        assert_eq!(
            conflicts,
            json!([
                {"path": "/a", "found": one},
                {"path": "/a", "found": one},
                {"path": "/gone", "found": {"type": "nothing"}},
                {"path": "/dir", "found": {"type": "directory"}},
            ])
        );

        // Without an expectation, nothing is lost that nobody mentioned.
        for (change, path, found) in [
            (
                json!({"type": "put", "path": "/dir", "blobRef": sha("new")}),
                "/dir",
                json!({"type": "directory"}),
            ),
            (
                json!({"type": "put", "path": "/a/b/c", "blobRef": sha("new")}),
                "/a",
                one.clone(),
            ),
            (
                json!({"type": "createDirectory", "path": "/a"}),
                "/a",
                one.clone(),
            ),
            (
                json!({"type": "createDirectory", "path": "/a/b"}),
                "/a",
                one.clone(),
            ),
            (
                json!({"type": "move", "path": "/a", "newPath": "/dir/b"}),
                "/dir/b",
                json!({"type": "file", "blobRef": sha("two")}),
            ),
            (
                json!({"type": "move", "path": "/dir", "newPath": "/a/x"}),
                "/a",
                one.clone(),
            ),
            (
                json!({"type": "move", "path": "/dir/b", "newPath": "/dir"}),
                "/dir",
                json!({"type": "directory"}),
            ),
            (
                json!({"type": "move", "path": "/gone", "newPath": "/x"}),
                "/gone",
                json!({"type": "nothing"}),
            ),
        ] {
            assert_eq!(
                fixture.conflicts(json!([change])).await,
                json!([{"path": path, "found": found}]),
                "{change}"
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn only_a_change_of_the_same_file_gets_in_the_way() {
        let fixture = Fixture::new(&[("/mine", "one"), ("/theirs", "one")]).await;
        let mine = json!({"type": "put", "path": "/mine", "blobRef": sha("new"), "executable": false,
            "expected": {"type": "file", "blobRef": sha("one")}});

        fixture.rival("/theirs", "two").await;
        let updated = fixture.update(json!({ "changes": [mine] })).await.unwrap();
        assert_eq!(updated.revision, 2);
        assert_eq!(fixture.files().await, ["/mine=new", "/theirs=two"]);

        // The rival gets there first with the same file.
        fixture.rival("/mine", "other").await;
        let error = fixture
            .update(json!({"changes": [
                {"type": "put", "path": "/mine", "blobRef": sha("two"), "expected": {"type": "file", "blobRef": sha("new")}},
            ]}))
            .await
            .unwrap_err();
        assert_eq!(
            serde_json::to_value(error.file_conflicts).unwrap(),
            json!([{"path": "/mine", "found": {"type": "file", "blobRef": sha("other")}}])
        );
        assert_eq!(fixture.files().await, ["/mine=other", "/theirs=two"]);

        // Whoever names a revision wants no repetition.
        fixture.rival("/theirs", "one").await;
        for expected_revision in [1, 3] {
            let error = fixture
                .update(json!({"expectedRevision": expected_revision, "changes": [
                    {"type": "remove", "path": "/mine"},
                ]}))
                .await
                .unwrap_err();
            assert_eq!(error.kind, AgentApiErrorKind::Conflict);
            assert_eq!(error.file_conflicts, None);
        }
        assert_eq!(fixture.files().await, ["/mine=other", "/theirs=one"]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn requests_that_make_no_sense_are_refused() {
        let fixture = Fixture::new(&[("/a/b", "one")]).await;
        for change in [
            json!({"type": "put", "path": "/x", "blobRef": sha("never stored")}),
            json!({"type": "put", "path": "/x", "blobRef": "sha256:short"}),
            json!({"type": "put", "path": "/", "blobRef": sha("new")}),
            json!({"type": "put", "path": "x", "blobRef": sha("new")}),
            json!({"type": "put", "path": "/x/../y", "blobRef": sha("new")}),
            json!({"type": "put", "path": "/x".repeat(300), "blobRef": sha("new")}),
            json!({"type": "put", "path": format!("/{}", "n".repeat(256)), "blobRef": sha("new")}),
            json!({"type": "createDirectory", "path": format!("/{}/x", "n".repeat(256))}),
            json!({"type": "move", "path": "/a/b", "newPath": format!("/{}", "n".repeat(256))}),
            json!({"type": "remove", "path": "/"}),
            json!({"type": "remove", "path": "/a", "expected": {"type": "file", "blobRef": "x"}}),
            json!({"type": "move", "path": "/a", "newPath": "/a/c"}),
        ] {
            let error = fixture
                .update(json!({ "changes": [change] }))
                .await
                .unwrap_err();
            assert_eq!(error.kind, AgentApiErrorKind::InvalidRequest, "{change}");
        }
        assert!(fixture.update(json!({"changes": []})).await.is_err());
        assert!(
            serde_json::from_value::<VfsWorkspaceFileChange>(
                json!({"type": "remove", "path": "/a", "expectedRef": "typo"})
            )
            .is_err()
        );
        assert_eq!(fixture.files().await, ["/a/", "/a/b=one x"]);
    }
}
