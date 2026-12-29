//! Whole snapshots: from files in memory, and as one document.
//!
//! The document is the form of a snapshot in the API, and the form in which
//! older snapshots are stored. Storing one always writes folder lists.

use harness::{
    BlobRef,
    storage::{BlobGraphStore, BlobStore},
};
use std::collections::{BTreeMap, BTreeSet};

use crate::{
    manifest::{VfsDirectory, VfsEntry, VfsError, VfsFile, VfsSnapshotManifest},
    path::VfsPath,
    tree::{
        EditedTree, TreeEdit, TreeEntry, check_new_directory, check_new_path, edit_tree, list_tree,
        store_directory,
    },
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InlineFile {
    pub path: VfsPath,
    pub bytes: Vec<u8>,
    pub media_type: Option<String>,
    pub executable: bool,
}

impl InlineFile {
    pub fn new(path: impl AsRef<str>, bytes: impl Into<Vec<u8>>) -> Result<Self, VfsError> {
        Ok(Self {
            path: VfsPath::parse(path)?,
            bytes: bytes.into(),
            media_type: None,
            executable: false,
        })
    }

    pub fn with_media_type(mut self, media_type: impl Into<String>) -> Self {
        self.media_type = Some(media_type.into());
        self
    }

    pub fn executable(mut self, executable: bool) -> Self {
        self.executable = executable;
        self
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VfsSnapshotLimits {
    pub max_files: u64,
    pub max_total_bytes: u64,
    pub max_single_file_bytes: u64,
    pub max_depth: usize,
}

impl VfsSnapshotLimits {
    pub const fn new(
        max_files: u64,
        max_total_bytes: u64,
        max_single_file_bytes: u64,
        max_depth: usize,
    ) -> Self {
        Self {
            max_files,
            max_total_bytes,
            max_single_file_bytes,
            max_depth,
        }
    }
}

impl Default for VfsSnapshotLimits {
    fn default() -> Self {
        Self {
            max_files: 100_000,
            max_total_bytes: 512 * 1024 * 1024,
            max_single_file_bytes: 128 * 1024 * 1024,
            max_depth: 64,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CreateInlineSnapshotRequest {
    pub files: Vec<InlineFile>,
    pub limits: VfsSnapshotLimits,
}

impl CreateInlineSnapshotRequest {
    pub fn new(files: Vec<InlineFile>) -> Self {
        Self {
            files,
            limits: VfsSnapshotLimits::default(),
        }
    }

    pub fn with_limits(mut self, limits: VfsSnapshotLimits) -> Self {
        self.limits = limits;
        self
    }
}

/// Store every file and the tree of all of them.
pub async fn create_inline_snapshot(
    blobs: &(impl BlobStore + ?Sized),
    blob_graph: Option<&dyn BlobGraphStore>,
    request: CreateInlineSnapshotRequest,
) -> Result<EditedTree, VfsError> {
    validate_inline_files(&request.files, request.limits)?;

    let mut staged = Vec::with_capacity(request.files.len());
    let mut contents = Vec::with_capacity(request.files.len());
    for file in request.files {
        staged.push((
            file.path,
            file.bytes.len() as u64,
            file.media_type,
            file.executable,
        ));
        contents.push(file.bytes);
    }
    let blob_refs = blobs.put_many(contents).await?;
    let edits = staged
        .into_iter()
        .zip(blob_refs)
        .map(|((path, size_bytes, media_type, executable), blob_ref)| {
            TreeEdit::file(
                path,
                VfsFile {
                    blob_ref,
                    size_bytes,
                    media_type,
                    executable,
                },
            )
        })
        .collect();
    edit_tree(blobs, blob_graph, None, edits).await
}

/// Distinct file sizes for bulk presence checks on snapshot commit or copy.
/// Two paths sharing a digest must also agree on its length.
pub fn manifest_blob_sizes(
    manifest: &VfsSnapshotManifest,
) -> Result<BTreeMap<BlobRef, u64>, VfsError> {
    fn walk(dir: &VfsDirectory, files: &mut BTreeMap<BlobRef, u64>) -> Result<(), VfsError> {
        for entry in dir.entries.values() {
            match entry {
                VfsEntry::Directory(dir) => walk(dir, files)?,
                VfsEntry::File(file) => {
                    if let Some(existing) = files.insert(file.blob_ref.clone(), file.size_bytes)
                        && existing != file.size_bytes
                    {
                        return Err(VfsError::InvalidManifest {
                            message: format!(
                                "vfs manifest references blob {} with conflicting sizes: {existing} and {}",
                                file.blob_ref, file.size_bytes
                            ),
                        });
                    }
                }
            }
        }
        Ok(())
    }
    let mut files = BTreeMap::new();
    walk(&manifest.root, &mut files)?;
    Ok(files)
}

/// A whole snapshot as one document. Reads every list.
pub async fn read_snapshot_manifest(
    blobs: &(impl BlobStore + ?Sized),
    snapshot_ref: &BlobRef,
) -> Result<VfsSnapshotManifest, VfsError> {
    let mut manifest = VfsSnapshotManifest::empty();
    for (path, entry) in list_tree(blobs, snapshot_ref).await? {
        let components = path.components();
        let Some((name, parents)) = components.split_last() else {
            continue;
        };
        let mut folder = &mut manifest.root;
        for parent in parents {
            // A folder is listed before what is in it.
            let Some(VfsEntry::Directory(child)) = folder.entries.get_mut(*parent) else {
                return Err(VfsError::NotFound { path: path.clone() });
            };
            folder = child;
        }
        let entry = match entry {
            TreeEntry::File(file) => {
                manifest.totals.files += 1;
                manifest.totals.bytes += file.size_bytes;
                VfsEntry::File(file)
            }
            TreeEntry::Directory => VfsEntry::Directory(VfsDirectory::default()),
        };
        folder.entries.insert((*name).to_owned(), entry);
    }
    Ok(manifest)
}

/// Store the tree that a document describes. Its files have to be stored
/// already.
pub async fn commit_snapshot_manifest(
    blobs: &(impl BlobStore + ?Sized),
    blob_graph: Option<&dyn BlobGraphStore>,
    manifest: &VfsSnapshotManifest,
) -> Result<EditedTree, VfsError> {
    manifest.validate()?;
    check_new_directory(&manifest.root)?;
    store_directory(blobs, blob_graph, &manifest.root).await
}

pub(crate) fn decode_snapshot_manifest(bytes: &[u8]) -> Result<VfsSnapshotManifest, VfsError> {
    let manifest: VfsSnapshotManifest =
        serde_json::from_slice(bytes).map_err(|source| VfsError::DecodeManifest { source })?;
    manifest.validate()?;
    Ok(manifest)
}

fn validate_inline_files(files: &[InlineFile], limits: VfsSnapshotLimits) -> Result<(), VfsError> {
    if files.len() as u64 > limits.max_files {
        return Err(VfsError::LimitExceeded {
            limit: "files",
            value: files.len() as u64,
            max: limits.max_files,
        });
    }

    let mut total_bytes = 0u64;
    let mut seen = BTreeSet::new();
    for file in files {
        if file.path.is_root() {
            return Err(VfsError::RootFile);
        }
        if !seen.insert(file.path.clone()) {
            return Err(VfsError::DuplicatePath {
                path: file.path.clone(),
            });
        }
        if file.path.depth() > limits.max_depth {
            return Err(VfsError::LimitExceeded {
                limit: "depth",
                value: file.path.depth() as u64,
                max: limits.max_depth as u64,
            });
        }
        check_new_path(&file.path)?;
        let file_bytes = file.bytes.len() as u64;
        if file_bytes > limits.max_single_file_bytes {
            return Err(VfsError::LimitExceeded {
                limit: "single_file_bytes",
                value: file_bytes,
                max: limits.max_single_file_bytes,
            });
        }
        total_bytes = total_bytes
            .checked_add(file_bytes)
            .ok_or(VfsError::LimitExceeded {
                limit: "total_bytes",
                value: u64::MAX,
                max: limits.max_total_bytes,
            })?;
        if total_bytes > limits.max_total_bytes {
            return Err(VfsError::LimitExceeded {
                limit: "total_bytes",
                value: total_bytes,
                max: limits.max_total_bytes,
            });
        }
    }

    for file in files {
        let mut folder = file.path.parent();
        while let Some(path) = folder {
            if seen.contains(&path) {
                return Err(VfsError::PathConflict {
                    path: file.path.clone(),
                    existing: "file",
                });
            }
            folder = path.parent();
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{VfsTotals, tree::read_tree_file};
    use harness::storage::InMemoryBlobStore;

    #[tokio::test(flavor = "current_thread")]
    async fn an_inline_snapshot_is_the_document_of_its_files() {
        let blobs = InMemoryBlobStore::new();
        let result = create_inline_snapshot(
            &blobs,
            None,
            CreateInlineSnapshotRequest::new(vec![
                InlineFile::new("README.md", b"# hello\n".to_vec())
                    .unwrap()
                    .with_media_type("text/markdown"),
                InlineFile::new("src/lib.rs", b"pub fn ok() {}\n".to_vec()).unwrap(),
                InlineFile::new("scripts/build.sh", b"#!/bin/sh\n".to_vec())
                    .unwrap()
                    .executable(true),
            ]),
        )
        .await
        .unwrap();
        assert_eq!(
            result.totals,
            VfsTotals {
                files: 3,
                bytes: 33
            }
        );
        let (readme, bytes) = read_tree_file(
            &blobs,
            &result.snapshot_ref,
            &VfsPath::parse("README.md").unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(bytes, b"# hello\n");
        assert_eq!(readme.media_type.as_deref(), Some("text/markdown"));

        let manifest = read_snapshot_manifest(&blobs, &result.snapshot_ref)
            .await
            .unwrap();
        assert_eq!(manifest.totals, result.totals);
        manifest.validate().unwrap();
        let Some(VfsEntry::Directory(scripts)) = manifest.root.entry("scripts") else {
            panic!("scripts should be a directory");
        };
        assert!(matches!(scripts.entry("build.sh"), Some(VfsEntry::File(file)) if file.executable));

        // Whoever stores the document gets the same tree.
        assert_eq!(
            commit_snapshot_manifest(&blobs, None, &manifest)
                .await
                .unwrap(),
            result
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn repeated_file_digests_must_agree_on_size() {
        let blobs = InMemoryBlobStore::new();
        let snapshot = create_inline_snapshot(
            &blobs,
            None,
            CreateInlineSnapshotRequest::new(vec![
                InlineFile::new("one", b"same".to_vec()).unwrap(),
                InlineFile::new("two", b"same".to_vec()).unwrap(),
            ]),
        )
        .await
        .unwrap();
        let mut manifest = read_snapshot_manifest(&blobs, &snapshot.snapshot_ref)
            .await
            .unwrap();
        let sizes = manifest_blob_sizes(&manifest).unwrap();
        assert_eq!(sizes.len(), 1);
        assert_eq!(sizes[&BlobRef::from_bytes(b"same")], 4);
        let VfsEntry::File(file) = manifest.root.entries.get_mut("two").unwrap() else {
            unreachable!()
        };
        file.size_bytes = 3;
        assert!(matches!(
            manifest_blob_sizes(&manifest),
            Err(VfsError::InvalidManifest { .. })
        ));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_document_has_to_be_valid() {
        let blobs = InMemoryBlobStore::new();
        let mut wrong_version = VfsSnapshotManifest::empty();
        wrong_version.schema_version = "wrong".to_owned();
        let mut wrong_totals = VfsSnapshotManifest::empty();
        wrong_totals.totals.files = 1;
        for manifest in [wrong_version, wrong_totals] {
            assert!(matches!(
                commit_snapshot_manifest(&blobs, None, &manifest).await,
                Err(VfsError::InvalidManifest { .. })
            ));
            let stored = blobs
                .put_bytes(serde_json::to_vec(&manifest).unwrap())
                .await
                .unwrap();
            assert!(matches!(
                read_snapshot_manifest(&blobs, &stored).await,
                Err(VfsError::InvalidManifest { .. })
            ));
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn inline_snapshot_rejects_duplicate_paths_before_writing() {
        let blobs = InMemoryBlobStore::new();
        let request = CreateInlineSnapshotRequest::new(vec![
            InlineFile::new("a.txt", b"one".to_vec()).unwrap(),
            InlineFile::new("/a.txt", b"two".to_vec()).unwrap(),
        ]);

        let error = create_inline_snapshot(&blobs, None, request)
            .await
            .unwrap_err();
        assert!(matches!(error, VfsError::DuplicatePath { .. }));
        assert!(!blobs.has_blob(&BlobRef::from_bytes(b"one")).await.unwrap());
        assert!(!blobs.has_blob(&BlobRef::from_bytes(b"two")).await.unwrap());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn inline_snapshot_rejects_file_directory_conflicts_before_writing() {
        let blobs = InMemoryBlobStore::new();
        let request = CreateInlineSnapshotRequest::new(vec![
            InlineFile::new("src", b"file".to_vec()).unwrap(),
            InlineFile::new("src/lib.rs", b"nested".to_vec()).unwrap(),
        ]);

        let error = create_inline_snapshot(&blobs, None, request)
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            VfsError::PathConflict {
                existing: "file",
                ..
            }
        ));
        assert!(!blobs.has_blob(&BlobRef::from_bytes(b"file")).await.unwrap());
        assert!(
            !blobs
                .has_blob(&BlobRef::from_bytes(b"nested"))
                .await
                .unwrap()
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn inline_snapshot_enforces_limits_before_writing() {
        let blobs = InMemoryBlobStore::new();
        let request = CreateInlineSnapshotRequest::new(vec![
            InlineFile::new("one.txt", b"1234".to_vec()).unwrap(),
            InlineFile::new("two.txt", b"56".to_vec()).unwrap(),
        ])
        .with_limits(VfsSnapshotLimits::new(10, 5, 10, 10));

        let error = create_inline_snapshot(&blobs, None, request)
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            VfsError::LimitExceeded {
                limit: "total_bytes",
                value: 6,
                max: 5
            }
        ));
        assert!(!blobs.has_blob(&BlobRef::from_bytes(b"1234")).await.unwrap());
        assert!(!blobs.has_blob(&BlobRef::from_bytes(b"56")).await.unwrap());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn inline_snapshot_rejects_root_file_and_deep_paths() {
        let blobs = InMemoryBlobStore::new();
        let root_request =
            CreateInlineSnapshotRequest::new(vec![InlineFile::new("/", b"root".to_vec()).unwrap()]);
        assert!(matches!(
            create_inline_snapshot(&blobs, None, root_request)
                .await
                .unwrap_err(),
            VfsError::RootFile
        ));

        let deep_request = CreateInlineSnapshotRequest::new(vec![
            InlineFile::new("a/b/c", b"deep".to_vec()).unwrap(),
        ])
        .with_limits(VfsSnapshotLimits::new(10, 100, 100, 2));
        assert!(matches!(
            create_inline_snapshot(&blobs, None, deep_request)
                .await
                .unwrap_err(),
            VfsError::LimitExceeded { limit: "depth", .. }
        ));
    }
}
