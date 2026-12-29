//! Workspace states as trees of folder lists.
//!
//! Each folder of a state has one list, stored as a blob under its hash. It
//! names the folder's files and, for each folder in it, the hash and the totals
//! of that folder's list. The snapshot ref is the hash of the top list.
//!
//! - Equal hashes mean that everything below is equal, so two states are
//!   compared by reading only the lists that differ.
//! - A change writes the lists from the changed entry up to the top. All others
//!   are shared with the earlier state.
//! - A list has a `contains` edge to each of its files and lists, so all of
//!   them stay as long as the snapshot does.
//!
//! States that were stored as one document are read as well. Their lists then
//! exist only in memory, until the first edit stores them.

use std::{
    collections::{BTreeMap, BTreeSet},
    mem,
    sync::{Arc, Mutex},
};

use harness::{
    BlobRef,
    storage::{BlobEdge, BlobGraphStore, BlobStore, record_contains_edges},
};
use serde::{Deserialize, Serialize};

use crate::{
    manifest::{VfsDirectory, VfsEntry, VfsError, VfsFile, VfsTotals, validate_name},
    path::VfsPath,
    snapshot::decode_snapshot_manifest,
};

mod admission;

pub(crate) use admission::check_new_directory;
pub use admission::{MAX_LIST_BYTES, MAX_NAME_BYTES, MAX_PATH_BYTES, admit_tree, check_new_path};
use admission::{Place, check_places_below, limit};

const FOLDER_LIST_SCHEMA_VERSION: &str = "lightspeed.vfs.folder.v1";
/// Every stored list starts like this, which tells it from the older documents.
const FOLDER_LIST_PREFIX: &[u8] = br#"{"schema_version":"lightspeed.vfs.folder.v1","#;

/// Lists that are read with one call.
const READ_BATCH: usize = 500;
/// Edges that are recorded with one call. A database checks two references for each,
/// and keeps the way it does so for a whole call.
const EDGE_BATCH: usize = 2_000;
/// What one listing or comparison may build. A tree shares lists, so a few small
/// blobs can describe an absurd number of entries with endless paths. This is far
/// more than a workspace needs.
const MAX_LISTING_BYTES: usize = 256 * 1024 * 1024;
/// What an entry takes besides its path, roughly.
const LISTED_ENTRY_BYTES: usize = 256;
/// The kind of the edges from a list. Only a list whose whole tree was checked has
/// them, see [`admit_tree`].
const LISTED: &str = "listed";
/// Entries that a [`TreeReader`] remembers.
const CACHED_ENTRIES: usize = 200_000;
/// Far deeper than real folders; keeps the work on nested folders bounded.
pub const MAX_TREE_DEPTH: usize = 256;

/// One entry of a tree.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TreeEntry {
    File(VfsFile),
    /// The folder itself, without what is in it.
    Directory,
}

impl TreeEntry {
    pub fn file(&self) -> Option<&VfsFile> {
        match self {
            Self::File(file) => Some(file),
            Self::Directory => None,
        }
    }

    pub fn is_directory(&self) -> bool {
        matches!(self, Self::Directory)
    }
}

/// A path whose entry differs between two trees.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreeDifference {
    pub path: VfsPath,
    pub left: Option<TreeEntry>,
    pub right: Option<TreeEntry>,
}

/// One step of a change. The steps of an edit apply in their order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreeEdit {
    pub path: VfsPath,
    /// - A file replaces what is there, also a folder with its contents.
    /// - A directory replaces a file. A folder that exists keeps its contents.
    /// - `None` removes the entry and everything below it, if it exists.
    pub entry: Option<TreeEntry>,
}

impl TreeEdit {
    pub fn file(path: VfsPath, file: VfsFile) -> Self {
        Self {
            path,
            entry: Some(TreeEntry::File(file)),
        }
    }

    pub fn directory(path: VfsPath) -> Self {
        Self {
            path,
            entry: Some(TreeEntry::Directory),
        }
    }

    pub fn remove(path: VfsPath) -> Self {
        Self { path, entry: None }
    }
}

/// A stored tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EditedTree {
    pub snapshot_ref: BlobRef,
    pub totals: VfsTotals,
}

/// Every path whose entry differs, ordered by path, so that a folder comes
/// before what is in it. `None` is the empty tree.
///
/// Reads only the lists that differ. A folder that only one side has is
/// reported with everything below it. A folder that both have is never
/// reported itself.
pub async fn diff_trees(
    blobs: &(impl BlobStore + ?Sized),
    left: Option<&BlobRef>,
    right: Option<&BlobRef>,
) -> Result<Vec<TreeDifference>, VfsError> {
    if left == right {
        return Ok(Vec::new());
    }
    let mut lists = ListReader::new(blobs);
    let left = lists.open_optional(left).await?;
    let right = lists.open_optional(right).await?;
    diff_folders(&lists, VfsPath::root(), left, right).await
}

/// Every entry below the root, ordered by path.
pub async fn list_tree(
    blobs: &(impl BlobStore + ?Sized),
    tree: &BlobRef,
) -> Result<Vec<(VfsPath, TreeEntry)>, VfsError> {
    list_tree_below(blobs, tree, &VfsPath::root()).await
}

/// Every entry below `folder`, ordered by path. The paths are those of the tree.
pub async fn list_tree_below(
    blobs: &(impl BlobStore + ?Sized),
    tree: &BlobRef,
    folder: &VfsPath,
) -> Result<Vec<(VfsPath, TreeEntry)>, VfsError> {
    let mut lists = ListReader::new(blobs);
    let list = lists.folder_list_ref(tree, folder).await?;
    Ok(diff_folders(&lists, folder.clone(), None, Some(list))
        .await?
        .into_iter()
        .filter_map(|difference| Some((difference.path, difference.right?)))
        .collect())
}

/// Number and size of all files, from the top list alone.
pub async fn tree_totals(
    blobs: &(impl BlobStore + ?Sized),
    tree: &BlobRef,
) -> Result<VfsTotals, VfsError> {
    Ok(ListReader::new(blobs).open(tree).await?.totals())
}

/// The entry at `path`. Reads one list per folder on the way.
pub async fn lookup_tree_path(
    blobs: &(impl BlobStore + ?Sized),
    tree: &BlobRef,
    path: &VfsPath,
) -> Result<TreeEntry, VfsError> {
    Ok(ListReader::new(blobs).lookup(tree, path).await?.entry())
}

/// What is directly in the folder at `path`, ordered by name.
pub async fn list_tree_folder(
    blobs: &(impl BlobStore + ?Sized),
    tree: &BlobRef,
    path: &VfsPath,
) -> Result<Vec<(String, TreeEntry)>, VfsError> {
    ListReader::new(blobs).list_folder(tree, path).await
}

/// The file at `path` and its content.
pub async fn read_tree_file(
    blobs: &(impl BlobStore + ?Sized),
    tree: &BlobRef,
    path: &VfsPath,
) -> Result<(VfsFile, Vec<u8>), VfsError> {
    let entry = lookup_tree_path(blobs, tree, path).await?;
    read_entry(blobs, path, entry).await
}

async fn read_entry(
    blobs: &(impl BlobStore + ?Sized),
    path: &VfsPath,
    entry: TreeEntry,
) -> Result<(VfsFile, Vec<u8>), VfsError> {
    let TreeEntry::File(file) = entry else {
        return Err(VfsError::NotAFile { path: path.clone() });
    };
    let bytes = blobs.read_bytes(&file.blob_ref).await?;
    if bytes.len() as u64 != file.size_bytes {
        return Err(invalid(format!(
            "file size mismatch for {path}: tree has {}, blob has {}",
            file.size_bytes,
            bytes.len()
        )));
    }
    Ok((file, bytes))
}

/// Repeated reads from the same trees, such as a search. It remembers the lists
/// that it has read, which can't become outdated. Clones share them.
#[derive(Clone)]
pub struct TreeReader {
    blobs: Arc<dyn BlobStore>,
    cache: Arc<Mutex<ListCache>>,
}

impl TreeReader {
    pub fn new(blobs: Arc<dyn BlobStore>) -> Self {
        Self {
            blobs,
            cache: Arc::default(),
        }
    }

    /// See [`lookup_tree_path`].
    pub async fn lookup(&self, tree: &BlobRef, path: &VfsPath) -> Result<TreeEntry, VfsError> {
        Ok(self.lists().lookup(tree, path).await?.entry())
    }

    /// See [`list_tree_folder`].
    pub async fn list_folder(
        &self,
        tree: &BlobRef,
        path: &VfsPath,
    ) -> Result<Vec<(String, TreeEntry)>, VfsError> {
        self.lists().list_folder(tree, path).await
    }

    /// See [`read_tree_file`].
    pub async fn read_file(
        &self,
        tree: &BlobRef,
        path: &VfsPath,
    ) -> Result<(VfsFile, Vec<u8>), VfsError> {
        let entry = self.lookup(tree, path).await?;
        read_entry(self.blobs.as_ref(), path, entry).await
    }

    fn lists(&self) -> ListReader<'_, dyn BlobStore> {
        ListReader {
            cache: Some(&self.cache),
            ..ListReader::new(self.blobs.as_ref())
        }
    }
}

type Lists = BTreeMap<BlobRef, Arc<FolderList>>;

#[derive(Default)]
struct ListCache {
    /// Opened trees, with the lists of those that are stored as one document.
    trees: BTreeMap<BlobRef, (FolderRef, Arc<Lists>)>,
    lists: Lists,
    entries: usize,
}

impl ListCache {
    /// Starting over when it is full is enough for one search.
    fn make_room(&mut self, entries: usize) {
        self.entries += entries;
        if self.entries > CACHED_ENTRIES {
            *self = Self {
                entries,
                ..Self::default()
            };
        }
    }

    fn add_list(&mut self, list_ref: &BlobRef, list: &Arc<FolderList>) {
        if !self.lists.contains_key(list_ref) {
            self.make_room(list.entries.len() + 1);
            self.lists.insert(list_ref.clone(), list.clone());
        }
    }

    fn add_tree(&mut self, tree: &BlobRef, folder: &FolderRef, unstored: &Arc<Lists>) {
        self.make_room(unstored.values().map(|list| list.entries.len() + 1).sum());
        self.trees
            .insert(tree.clone(), (folder.clone(), unstored.clone()));
    }
}

/// Apply `edits` in their order and store the result. `None` as the base is the
/// empty tree. Missing parents are created; a file in the place of a parent
/// becomes a folder.
///
/// Reads and writes only the lists from the changed entries up to the top. The
/// contents of new files have to be stored already. If the edits change
/// nothing, the result is `base` itself and nothing is written.
pub async fn edit_tree(
    blobs: &(impl BlobStore + ?Sized),
    blob_graph: Option<&dyn BlobGraphStore>,
    base: Option<&BlobRef>,
    edits: Vec<TreeEdit>,
) -> Result<EditedTree, VfsError> {
    let mut editor = TreeEditor::open(blobs, base).await?;
    editor.prepare(edits.iter().map(|edit| &edit.path)).await?;
    for edit in edits {
        editor.apply(edit).await?;
    }
    editor.store(blob_graph).await
}

/// A tree that is edited step by step, by somebody who looks at it in between.
/// Without that, [`edit_tree`] does the same with one call. Reads only the lists
/// on the way to what is looked at or edited, and writes only in [`Self::store`].
pub struct TreeEditor<'a, B: ?Sized> {
    blobs: &'a B,
    lists: ListReader<'a, B>,
    /// The tree that was opened, and its top list.
    base: Option<(BlobRef, FolderRef)>,
    root: Node,
}

impl<'a, B: BlobStore + ?Sized> TreeEditor<'a, B> {
    pub async fn open(blobs: &'a B, base: Option<&BlobRef>) -> Result<Self, VfsError> {
        let mut lists = ListReader::new(blobs);
        let base = match base {
            Some(tree) => Some((tree.clone(), lists.open(tree).await?)),
            None => None,
        };
        let root = match &base {
            Some((_, folder)) => Node::Stored(folder.clone()),
            None => Node::Open(BTreeMap::new()),
        };
        Ok(Self {
            blobs,
            lists,
            base,
            root,
        })
    }

    /// Read the lists on the way to all of `paths` at once. Every step does it for
    /// itself as well, but then each list costs one read of its own.
    pub async fn prepare(
        &mut self,
        paths: impl IntoIterator<Item = &VfsPath>,
    ) -> Result<(), VfsError> {
        let paths: Vec<Vec<&str>> = paths.into_iter().map(VfsPath::components).collect();
        open_folders(&self.lists, &mut self.root, &paths).await
    }

    /// What is at `path` now, `None` if there is nothing.
    pub async fn entry(&mut self, path: &VfsPath) -> Result<Option<TreeEntry>, VfsError> {
        let components = path.components();
        self.open_parents(&components).await?;
        Ok(node_at(&mut self.root, &components).map(|node| match node {
            Node::File(file) => TreeEntry::File(file.clone()),
            Node::Stored(_) | Node::Open(_) => TreeEntry::Directory,
        }))
    }

    pub async fn apply(&mut self, edit: TreeEdit) -> Result<(), VfsError> {
        limit("depth", edit.path.depth() as u64, MAX_TREE_DEPTH as u64)?;
        self.open_parents(&edit.path.components()).await?;
        let node = match edit.entry {
            Some(TreeEntry::File(file)) => Some(Node::File(file)),
            Some(TreeEntry::Directory) => Some(Node::Open(BTreeMap::new())),
            None => None,
        };
        place(&mut self.root, &edit.path, node)
    }

    /// Move the entry at `from` to `to`, a folder with everything in it. It takes
    /// the place of what is at `to`. No list of a moved folder is read or written.
    pub async fn move_entry(&mut self, from: &VfsPath, to: &VfsPath) -> Result<(), VfsError> {
        limit("depth", to.depth() as u64, MAX_TREE_DEPTH as u64)?;
        self.open_parents(&from.components()).await?;
        self.open_parents(&to.components()).await?;
        if from == to {
            return Ok(());
        }
        if to.starts_with(from) || from.starts_with(to) {
            return Err(VfsError::MoveIntoItself { path: from.clone() });
        }
        let Some(node) = take(&mut self.root, from) else {
            return Err(VfsError::NotFound { path: from.clone() });
        };
        place(&mut self.root, to, None)?;
        place(&mut self.root, to, Some(node))
    }

    /// Fail if something in the folder at `from` would have too long a path at `to`.
    /// Reads the whole folder if its new path is longer.
    pub async fn check_move(&mut self, from: &VfsPath, to: &VfsPath) -> Result<(), VfsError> {
        check_new_path(to)?;
        let (place, old) = (Place::of(to), Place::of(from));
        if !place.exceeds(old) {
            return Ok(());
        }
        self.open_parents(&from.components()).await?;
        let mut folders = BTreeMap::new();
        let mut open: Vec<(&Node, Place)> = node_at(&mut self.root, &from.components())
            .map(|node| (&*node, place))
            .into_iter()
            .collect();
        while let Some((node, place)) = open.pop() {
            place.check()?;
            match node {
                Node::File(_) => {}
                Node::Stored(folder) => place.add_to(&mut folders, folder),
                Node::Open(entries) => open.extend(
                    entries
                        .iter()
                        .map(|(name, node)| (node, place.below(name.len()))),
                ),
            }
        }
        check_places_below(&self.lists, folders).await
    }

    /// Store the result. If it is the tree that was opened, that one is returned
    /// and nothing is written.
    pub async fn store(
        self,
        blob_graph: Option<&dyn BlobGraphStore>,
    ) -> Result<EditedTree, VfsError> {
        let mut new = NewLists::default();
        let folder = seal(self.root, &mut new)?;
        let snapshot_ref = match self.base {
            Some((base, base_folder)) if base_folder.list_ref == folder.list_ref => base,
            _ => {
                for unstored in &self.lists.unstored {
                    new.add_unstored(unstored)?;
                }
                new.store(self.blobs, blob_graph).await?;
                folder.list_ref.clone()
            }
        };
        Ok(EditedTree {
            snapshot_ref,
            totals: folder.totals(),
        })
    }

    async fn open_parents(&mut self, path: &[&str]) -> Result<(), VfsError> {
        let parents = path.len().saturating_sub(1);
        while let Some((depth, folder)) = stored_folder(&self.root, &path[..parents]) {
            let list = self.lists.read_one(&folder).await?;
            if let Some(node) = node_at(&mut self.root, &path[..depth]) {
                *node = opened(&list);
            }
        }
        Ok(())
    }
}

/// Every blob that a snapshot consists of, for whoever copies one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreeBlobs {
    pub totals: VfsTotals,
    /// The lists, among them the snapshot itself.
    pub lists: BTreeSet<BlobRef>,
    /// The files with their sizes.
    pub files: BTreeMap<BlobRef, u64>,
    /// The edges that a store of the snapshot has to record.
    pub edges: Vec<BlobEdge>,
}

/// What a stored snapshot consists of. A snapshot that is one document stays
/// one.
pub async fn tree_blobs(
    blobs: &(impl BlobStore + ?Sized),
    tree: &BlobRef,
) -> Result<TreeBlobs, VfsError> {
    let mut lists = ListReader::new(blobs);
    let folder = lists.open(tree).await?;
    let mut result = TreeBlobs {
        totals: folder.totals(),
        lists: BTreeSet::from([tree.clone()]),
        files: BTreeMap::new(),
        edges: Vec::new(),
    };
    let is_document = folder.list_ref != *tree;
    let mut seen = BTreeSet::from([folder.list_ref.clone()]);
    let mut level = vec![folder];
    while !level.is_empty() {
        let read = lists.read(&level.iter().collect::<Vec<_>>()).await?;
        let mut below = Vec::new();
        for (folder, list) in level.iter().zip(read) {
            let mut children = BTreeSet::new();
            for entry in list.entries.values() {
                match entry {
                    ListEntry::File(file) => {
                        let size = *result
                            .files
                            .entry(file.blob_ref.clone())
                            .or_insert(file.size);
                        if size != file.size {
                            return Err(conflicting_sizes(&file.blob_ref, size, file.size));
                        }
                        children.insert(file.blob_ref.clone());
                    }
                    ListEntry::Folder(folder) => {
                        children.insert(folder.list_ref.clone());
                        if seen.insert(folder.list_ref.clone()) {
                            below.push(folder.clone());
                        }
                    }
                }
            }
            if !is_document {
                result.edges.extend(
                    children
                        .into_iter()
                        .map(|child| list_edge(&folder.list_ref, child)),
                );
            }
        }
        level = below;
    }
    if is_document {
        result.edges = result
            .files
            .keys()
            .map(|file| BlobEdge::contains(tree.clone(), file.clone()))
            .collect();
    } else {
        result.lists = seen;
    }
    Ok(result)
}

/// Store a whole tree that is in memory.
pub(crate) async fn store_directory(
    blobs: &(impl BlobStore + ?Sized),
    blob_graph: Option<&dyn BlobGraphStore>,
    directory: &VfsDirectory,
) -> Result<EditedTree, VfsError> {
    let mut lists = BTreeMap::new();
    let folder = lists_of_directory(directory, &mut lists)?;
    let mut new = NewLists::default();
    for list in lists.values() {
        new.add(list)?;
    }
    new.store(blobs, blob_graph).await?;
    Ok(EditedTree {
        totals: folder.totals(),
        snapshot_ref: folder.list_ref,
    })
}

/// The stored form of one folder.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FolderList {
    schema_version: String,
    entries: BTreeMap<String, ListEntry>,
}

/// Names are short, because a folder can have thousands of entries. Clients
/// compute the refs of snapshots themselves, so a change here breaks them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ListEntry {
    File(ListedFile),
    Folder(FolderRef),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ListedFile {
    #[serde(rename = "ref")]
    blob_ref: BlobRef,
    size: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    media_type: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    executable: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FolderRef {
    #[serde(rename = "ref")]
    list_ref: BlobRef,
    files: u64,
    bytes: u64,
}

impl FolderRef {
    fn totals(&self) -> VfsTotals {
        VfsTotals {
            files: self.files,
            bytes: self.bytes,
        }
    }
}

impl From<VfsFile> for ListedFile {
    fn from(file: VfsFile) -> Self {
        Self {
            blob_ref: file.blob_ref,
            size: file.size_bytes,
            media_type: file.media_type,
            executable: file.executable,
        }
    }
}

impl From<ListedFile> for VfsFile {
    fn from(file: ListedFile) -> Self {
        Self {
            blob_ref: file.blob_ref,
            size_bytes: file.size,
            media_type: file.media_type,
            executable: file.executable,
        }
    }
}

impl ListEntry {
    fn entry(&self) -> TreeEntry {
        match self {
            Self::File(file) => TreeEntry::File(file.clone().into()),
            Self::Folder(_) => TreeEntry::Directory,
        }
    }

    fn media_type_bytes(&self) -> usize {
        match self {
            Self::File(file) => file.media_type.as_ref().map_or(0, String::len),
            Self::Folder(_) => 0,
        }
    }

    fn folder(&self) -> Option<&FolderRef> {
        match self {
            Self::File(_) => None,
            Self::Folder(folder) => Some(folder),
        }
    }
}

impl FolderList {
    fn new(entries: BTreeMap<String, ListEntry>) -> Self {
        Self {
            schema_version: FOLDER_LIST_SCHEMA_VERSION.to_owned(),
            entries,
        }
    }

    fn encode(&self) -> Result<Vec<u8>, VfsError> {
        let bytes =
            serde_json::to_vec(self).map_err(|source| VfsError::EncodeManifest { source })?;
        debug_assert!(is_folder_list(&bytes));
        Ok(bytes)
    }

    /// Anybody can store bytes and name them as a snapshot, so nothing about a
    /// list is taken for granted.
    fn decode(bytes: &[u8]) -> Result<Self, VfsError> {
        let list: Self =
            serde_json::from_slice(bytes).map_err(|source| VfsError::DecodeManifest { source })?;
        for name in list.entries.keys() {
            validate_name(name)?;
        }
        Ok(list)
    }

    fn totals(&self) -> Result<VfsTotals, VfsError> {
        let mut totals = VfsTotals::default();
        for entry in self.entries.values() {
            let (files, bytes) = match entry {
                ListEntry::File(file) => (1, file.size),
                ListEntry::Folder(folder) => (folder.files, folder.bytes),
            };
            totals.files = totals
                .files
                .checked_add(files)
                .ok_or_else(|| invalid("file count overflowed u64"))?;
            totals.bytes = totals
                .bytes
                .checked_add(bytes)
                .ok_or_else(|| invalid("byte total overflowed u64"))?;
        }
        Ok(totals)
    }
}

fn is_folder_list(bytes: &[u8]) -> bool {
    bytes.starts_with(FOLDER_LIST_PREFIX)
}

fn list_edge(list: &BlobRef, child: BlobRef) -> BlobEdge {
    BlobEdge::new(list.clone(), child, LISTED)
}

fn conflicting_sizes(blob_ref: &BlobRef, one: u64, other: u64) -> VfsError {
    invalid(format!(
        "blob {blob_ref} has conflicting sizes: {one} and {other}"
    ))
}

fn invalid(message: impl Into<String>) -> VfsError {
    VfsError::InvalidManifest {
        message: message.into(),
    }
}

/// Reads the lists of one or two trees.
struct ListReader<'a, B: ?Sized> {
    blobs: &'a B,
    cache: Option<&'a Mutex<ListCache>>,
    /// Lists that were read to open a tree.
    opened: Lists,
    /// Lists of trees that are stored as one document.
    unstored: Vec<Arc<Lists>>,
}

impl<'a, B: BlobStore + ?Sized> ListReader<'a, B> {
    fn new(blobs: &'a B) -> Self {
        Self {
            blobs,
            cache: None,
            opened: BTreeMap::new(),
            unstored: Vec::new(),
        }
    }

    fn with_cache<T>(&self, use_cache: impl FnOnce(&mut ListCache) -> T) -> Option<T> {
        self.cache
            .map(|cache| use_cache(&mut cache.lock().expect("list cache poisoned")))
    }

    async fn open_optional(
        &mut self,
        tree: Option<&BlobRef>,
    ) -> Result<Option<FolderRef>, VfsError> {
        match tree {
            Some(tree) => self.open(tree).await.map(Some),
            None => Ok(None),
        }
    }

    async fn open(&mut self, tree: &BlobRef) -> Result<FolderRef, VfsError> {
        if let Some((folder, unstored)) = self
            .with_cache(|cache| cache.trees.get(tree).cloned())
            .flatten()
        {
            self.unstored.push(unstored);
            return Ok(folder);
        }
        let bytes = self.blobs.read_bytes(tree).await?;
        let mut unstored = BTreeMap::new();
        let folder = if is_folder_list(&bytes) {
            let list = Arc::new(FolderList::decode(&bytes)?);
            let totals = list.totals()?;
            self.with_cache(|cache| cache.add_list(tree, &list));
            self.opened.insert(tree.clone(), list);
            FolderRef {
                list_ref: tree.clone(),
                files: totals.files,
                bytes: totals.bytes,
            }
        } else {
            let manifest = decode_snapshot_manifest(&bytes)?;
            lists_of_directory(&manifest.root, &mut unstored)?
        };
        let unstored = Arc::new(unstored);
        self.with_cache(|cache| cache.add_tree(tree, &folder, &unstored));
        self.unstored.push(unstored);
        Ok(folder)
    }

    fn known(&self, list_ref: &BlobRef) -> Option<Arc<FolderList>> {
        self.opened
            .get(list_ref)
            .or_else(|| self.unstored.iter().find_map(|lists| lists.get(list_ref)))
            .cloned()
            .or_else(|| {
                self.with_cache(|cache| cache.lists.get(list_ref).cloned())
                    .flatten()
            })
    }

    /// The lists of `folders`, in their order.
    async fn read(&self, folders: &[&FolderRef]) -> Result<Vec<Arc<FolderList>>, VfsError> {
        let mut lists: Lists = BTreeMap::new();
        let mut missing = BTreeSet::new();
        for folder in folders {
            match self.known(&folder.list_ref) {
                Some(list) => {
                    lists.insert(folder.list_ref.clone(), list);
                }
                None => {
                    missing.insert(folder.list_ref.clone());
                }
            }
        }
        let missing: Vec<BlobRef> = missing.into_iter().collect();
        for batch in missing.chunks(READ_BATCH) {
            let contents = self.blobs.read_many(batch).await?;
            for (list_ref, bytes) in batch.iter().zip(contents) {
                let list = Arc::new(FolderList::decode(&bytes)?);
                self.with_cache(|cache| cache.add_list(list_ref, &list));
                lists.insert(list_ref.clone(), list);
            }
        }
        folders
            .iter()
            .map(|folder| {
                let list = lists
                    .get(&folder.list_ref)
                    .ok_or_else(|| invalid(format!("list {} was not read", folder.list_ref)))?;
                if list.totals()? != folder.totals() {
                    return Err(invalid(format!(
                        "totals of list {} do not match its folder",
                        folder.list_ref
                    )));
                }
                Ok(list.clone())
            })
            .collect()
    }

    async fn read_one(&self, folder: &FolderRef) -> Result<Arc<FolderList>, VfsError> {
        Ok(self.read(&[folder]).await?.remove(0))
    }

    async fn lookup(&mut self, tree: &BlobRef, path: &VfsPath) -> Result<ListEntry, VfsError> {
        let mut current = ListEntry::Folder(self.open(tree).await?);
        let mut current_path = VfsPath::root();
        for name in path.components() {
            let ListEntry::Folder(folder) = &current else {
                return Err(VfsError::NotADirectory { path: current_path });
            };
            let list = self.read_one(folder).await?;
            current_path = current_path.join(name)?;
            current = list.entries.get(name).cloned().ok_or(VfsError::NotFound {
                path: current_path.clone(),
            })?;
        }
        Ok(current)
    }

    async fn list_folder(
        &mut self,
        tree: &BlobRef,
        path: &VfsPath,
    ) -> Result<Vec<(String, TreeEntry)>, VfsError> {
        let folder = self.folder_list_ref(tree, path).await?;
        let list = self.read_one(&folder).await?;
        Ok(list
            .entries
            .iter()
            .map(|(name, entry)| (name.clone(), entry.entry()))
            .collect())
    }

    async fn folder_list_ref(
        &mut self,
        tree: &BlobRef,
        path: &VfsPath,
    ) -> Result<FolderRef, VfsError> {
        match self.lookup(tree, path).await? {
            ListEntry::Folder(folder) => Ok(folder),
            ListEntry::File(_) => Err(VfsError::NotADirectory { path: path.clone() }),
        }
    }
}

/// Compare two folders at `path`, one level at a time, so that a level needs
/// one read.
async fn diff_folders<B: BlobStore + ?Sized>(
    lists: &ListReader<'_, B>,
    path: VfsPath,
    left: Option<FolderRef>,
    right: Option<FolderRef>,
) -> Result<Vec<TreeDifference>, VfsError> {
    let same = |left: Option<&FolderRef>, right: Option<&FolderRef>| {
        left.map(|folder| &folder.list_ref) == right.map(|folder| &folder.list_ref)
    };
    let mut differences = Vec::new();
    let mut built = 0;
    let mut level = Vec::new();
    if !same(left.as_ref(), right.as_ref()) {
        level.push((path, left, right));
    }
    while !level.is_empty() {
        let folders: Vec<&FolderRef> = level
            .iter()
            .flat_map(|(_, left, right)| [left.as_ref(), right.as_ref()])
            .flatten()
            .collect();
        let mut read = lists.read(&folders).await?.into_iter();
        let mut below = Vec::new();
        for (path, left, right) in &level {
            let left = left.as_ref().and_then(|_| read.next());
            let right = right.as_ref().and_then(|_| read.next());
            let names: BTreeSet<&String> = [&left, &right]
                .into_iter()
                .flatten()
                .flat_map(|list| list.entries.keys())
                .collect();
            for name in names {
                let left = left.as_ref().and_then(|list| list.entries.get(name));
                let right = right.as_ref().and_then(|list| list.entries.get(name));
                if left == right {
                    continue;
                }
                let path = path.join(name)?;
                let media_types: usize = [left, right]
                    .into_iter()
                    .flatten()
                    .map(ListEntry::media_type_bytes)
                    .sum();
                built += LISTED_ENTRY_BYTES + path.as_str().len() + media_types;
                limit("listing_bytes", built as u64, MAX_LISTING_BYTES as u64)?;
                let left_folder = left.and_then(ListEntry::folder);
                let right_folder = right.and_then(ListEntry::folder);
                if !same(left_folder, right_folder) {
                    below.push((path.clone(), left_folder.cloned(), right_folder.cloned()));
                }
                if left_folder.is_none() || right_folder.is_none() {
                    differences.push(TreeDifference {
                        path,
                        left: left.map(ListEntry::entry),
                        right: right.map(ListEntry::entry),
                    });
                }
            }
        }
        level = below;
    }
    differences.sort_by(|left, right| left.path.cmp(&right.path));
    Ok(differences)
}

/// A folder tree while it is edited.
enum Node {
    File(VfsFile),
    /// A folder that no edit touches.
    Stored(FolderRef),
    Open(BTreeMap<String, Node>),
}

/// Read the lists of all folders on the way to `paths`, one level at a time.
async fn open_folders<B: BlobStore + ?Sized>(
    lists: &ListReader<'_, B>,
    root: &mut Node,
    paths: &[Vec<&str>],
) -> Result<(), VfsError> {
    let deepest = paths.iter().map(Vec::len).max().unwrap_or(0);
    for depth in 0..deepest {
        let folders: BTreeSet<&[&str]> = paths
            .iter()
            .filter(|path| path.len() > depth)
            .map(|path| &path[..depth])
            .collect();
        let mut stored = Vec::new();
        for path in folders {
            if let Some(Node::Stored(folder)) = node_at(root, path) {
                stored.push((path, folder.clone()));
            }
        }
        let refs: Vec<&FolderRef> = stored.iter().map(|(_, folder)| folder).collect();
        let read = lists.read(&refs).await?;
        for ((path, _), list) in stored.iter().zip(read) {
            if let Some(node) = node_at(root, path) {
                *node = opened(&list);
            }
        }
    }
    Ok(())
}

fn opened(list: &FolderList) -> Node {
    Node::Open(
        list.entries
            .iter()
            .map(|(name, entry)| {
                let node = match entry {
                    ListEntry::File(file) => Node::File(file.clone().into()),
                    ListEntry::Folder(folder) => Node::Stored(folder.clone()),
                };
                (name.clone(), node)
            })
            .collect(),
    )
}

/// The first folder on the way to `path`, or at it, that is not read yet, with
/// its depth.
fn stored_folder(root: &Node, path: &[&str]) -> Option<(usize, FolderRef)> {
    let mut node = root;
    for depth in 0..=path.len() {
        match node {
            Node::Stored(folder) => return Some((depth, folder.clone())),
            Node::File(_) => return None,
            Node::Open(entries) => node = entries.get(*path.get(depth)?)?,
        }
    }
    None
}

fn node_at<'a>(root: &'a mut Node, path: &[&str]) -> Option<&'a mut Node> {
    let mut node = root;
    for name in path {
        let Node::Open(entries) = node else {
            return None;
        };
        node = entries.get_mut(*name)?;
    }
    Some(node)
}

/// Take the entry at `path` out of the tree.
fn take(root: &mut Node, path: &VfsPath) -> Option<Node> {
    let components = path.components();
    let (name, parents) = components.split_last()?;
    match node_at(root, parents)? {
        Node::Open(entries) => entries.remove(*name),
        Node::File(_) | Node::Stored(_) => None,
    }
}

/// Put `node` at `path`, or remove what is there. An empty folder leaves a folder
/// that exists as it is.
fn place(root: &mut Node, path: &VfsPath, node: Option<Node>) -> Result<(), VfsError> {
    let components = path.components();
    let Some((name, parents)) = components.split_last() else {
        match node {
            Some(Node::File(_)) => return Err(VfsError::RootFile),
            Some(_) => {}
            None => *root = Node::Open(BTreeMap::new()),
        }
        return Ok(());
    };
    let Some(node) = node else {
        // Nothing is below a missing folder or a file.
        take(root, path);
        return Ok(());
    };
    let mut folder = root;
    for parent in parents {
        folder = open_entries(folder)?
            .entry((*parent).to_owned())
            .or_insert_with(|| Node::Open(BTreeMap::new()));
        if matches!(folder, Node::File(_)) {
            *folder = Node::Open(BTreeMap::new());
        }
    }
    let entries = open_entries(folder)?;
    let is_empty_folder = matches!(&node, Node::Open(entries) if entries.is_empty());
    if is_empty_folder && matches!(entries.get(*name), Some(Node::Stored(_) | Node::Open(_))) {
        return Ok(());
    }
    entries.insert((*name).to_owned(), node);
    Ok(())
}

fn open_entries(node: &mut Node) -> Result<&mut BTreeMap<String, Node>, VfsError> {
    match node {
        Node::Open(entries) => Ok(entries),
        // `open_parents` has opened every folder on the way to an edit.
        Node::File(_) | Node::Stored(_) => Err(invalid("a folder was not read before its edit")),
    }
}

/// Turn an edited folder into lists, the lowest first.
fn seal(node: Node, new: &mut NewLists) -> Result<FolderRef, VfsError> {
    let entries = match node {
        Node::Open(entries) => entries,
        Node::Stored(folder) => return Ok(folder),
        Node::File(_) => return Err(VfsError::RootFile),
    };
    let mut listed = BTreeMap::new();
    for (name, node) in entries {
        let entry = match node {
            Node::File(file) => ListEntry::File(file.into()),
            folder => ListEntry::Folder(seal(folder, new)?),
        };
        listed.insert(name, entry);
    }
    new.add(&FolderList::new(listed))
}

/// The lists of a folder tree in memory, and the ref of its top list.
fn lists_of_directory(directory: &VfsDirectory, lists: &mut Lists) -> Result<FolderRef, VfsError> {
    let mut entries = BTreeMap::new();
    for (name, entry) in &directory.entries {
        let entry = match entry {
            VfsEntry::File(file) => ListEntry::File(file.clone().into()),
            VfsEntry::Directory(directory) => {
                ListEntry::Folder(lists_of_directory(directory, lists)?)
            }
        };
        entries.insert(name.clone(), entry);
    }
    let list = FolderList::new(entries);
    let totals = list.totals()?;
    let list_ref = BlobRef::from_bytes(&list.encode()?);
    lists.insert(list_ref.clone(), Arc::new(list));
    Ok(FolderRef {
        list_ref,
        files: totals.files,
        bytes: totals.bytes,
    })
}

/// Lists whose edges are not recorded yet, and which may not be stored either.
#[derive(Default)]
struct NewLists {
    lists: BTreeMap<BlobRef, NewList>,
}

struct NewList {
    bytes: Vec<u8>,
    totals: VfsTotals,
    files: BTreeSet<BlobRef>,
    folders: BTreeSet<BlobRef>,
}

impl NewLists {
    fn add(&mut self, list: &FolderList) -> Result<FolderRef, VfsError> {
        let totals = list.totals()?;
        let bytes = list.encode()?;
        let list_ref = BlobRef::from_bytes(&bytes);
        self.lists.entry(list_ref.clone()).or_insert_with(|| {
            let mut new = NewList {
                bytes,
                totals,
                files: BTreeSet::new(),
                folders: BTreeSet::new(),
            };
            for entry in list.entries.values() {
                match entry {
                    ListEntry::File(file) => new.files.insert(file.blob_ref.clone()),
                    ListEntry::Folder(folder) => new.folders.insert(folder.list_ref.clone()),
                };
            }
            new
        });
        Ok(FolderRef {
            list_ref,
            files: totals.files,
            bytes: totals.bytes,
        })
    }

    /// Whether this list was added, with the totals that the folder says.
    fn has(&self, folder: &FolderRef) -> bool {
        self.lists
            .get(&folder.list_ref)
            .is_some_and(|list| list.totals == folder.totals())
    }

    /// Add the lists that so far exist only within a document and are used by
    /// the new lists.
    fn add_unstored(&mut self, unstored: &Lists) -> Result<(), VfsError> {
        if unstored.is_empty() {
            return Ok(());
        }
        let mut folders: Vec<BlobRef> = self
            .lists
            .values()
            .flat_map(|list| list.folders.iter().cloned())
            .collect();
        while let Some(folder) = folders.pop() {
            if !self.lists.contains_key(&folder)
                && let Some(list) = unstored.get(&folder)
            {
                self.add(list)?;
                folders.extend(
                    list.entries
                        .values()
                        .filter_map(|entry| entry.folder().map(|folder| folder.list_ref.clone())),
                );
            }
        }
        Ok(())
    }

    async fn store(
        mut self,
        blobs: &(impl BlobStore + ?Sized),
        blob_graph: Option<&dyn BlobGraphStore>,
    ) -> Result<(), VfsError> {
        let contents = self
            .lists
            .values_mut()
            .map(|list| mem::take(&mut list.bytes))
            .collect();
        blobs.put_many(contents).await?;
        match blob_graph {
            Some(blob_graph) => self.record_edges(blob_graph).await,
            None => Ok(()),
        }
    }

    /// Edges say that a list was checked with everything below it. So the lowest
    /// lists come first, and all edges of a list are recorded together.
    async fn record_edges(self, blob_graph: &dyn BlobGraphStore) -> Result<(), VfsError> {
        let mut edges = Vec::new();
        for list_ref in self.lowest_first() {
            let list = &self.lists[list_ref];
            let children: BTreeSet<&BlobRef> = list.files.union(&list.folders).collect();
            edges.extend(
                children
                    .into_iter()
                    .map(|child| list_edge(list_ref, child.clone())),
            );
            if edges.len() >= EDGE_BATCH {
                blob_graph.record_blob_edges(mem::take(&mut edges)).await?;
            }
        }
        if !edges.is_empty() {
            blob_graph.record_blob_edges(edges).await?;
        }
        Ok(())
    }

    fn lowest_first(&self) -> Vec<&BlobRef> {
        let mut order = Vec::with_capacity(self.lists.len());
        let mut seen = BTreeSet::new();
        for top in self.lists.keys() {
            // A list is met a second time once everything below it is in order.
            let mut open = vec![(top, false)];
            while let Some((list_ref, below_is_done)) = open.pop() {
                if below_is_done {
                    order.push(list_ref);
                } else if let Some((list_ref, list)) = self.lists.get_key_value(list_ref)
                    && seen.insert(list_ref)
                {
                    open.push((list_ref, true));
                    open.extend(list.folders.iter().map(|folder| (folder, false)));
                }
            }
        }
        order
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashSet,
        sync::atomic::{AtomicU64, Ordering},
    };

    use async_trait::async_trait;
    use harness::storage::{BlobInfo, BlobStoreError, InMemoryBlobStore, blobs::collect_blob_refs};

    use super::*;
    use crate::snapshot::{commit_snapshot_manifest, read_snapshot_manifest};

    /// Counts what passes between the trees and the store.
    #[derive(Default)]
    struct CountingStore {
        blobs: InMemoryBlobStore,
        reads: AtomicU64,
        read_bytes: AtomicU64,
        writes: AtomicU64,
        written_bytes: AtomicU64,
        edges: AtomicU64,
        /// The contents of files are not stored in these tests, so only the parents
        /// of edges are kept.
        parents: Mutex<BTreeSet<BlobRef>>,
    }

    impl CountingStore {
        /// Reads, bytes read, writes, bytes written and edges since the last call.
        fn take(&self) -> [u64; 5] {
            [
                &self.reads,
                &self.read_bytes,
                &self.writes,
                &self.written_bytes,
                &self.edges,
            ]
            .map(|count| count.swap(0, Ordering::Relaxed))
        }
    }

    #[async_trait]
    impl BlobStore for CountingStore {
        async fn put_bytes(&self, bytes: Vec<u8>) -> Result<BlobRef, BlobStoreError> {
            self.writes.fetch_add(1, Ordering::Relaxed);
            self.written_bytes
                .fetch_add(bytes.len() as u64, Ordering::Relaxed);
            self.blobs.put_bytes(bytes).await
        }

        async fn read_bytes(&self, blob_ref: &BlobRef) -> Result<Vec<u8>, BlobStoreError> {
            let bytes = self.blobs.read_bytes(blob_ref).await?;
            self.reads.fetch_add(1, Ordering::Relaxed);
            self.read_bytes
                .fetch_add(bytes.len() as u64, Ordering::Relaxed);
            Ok(bytes)
        }

        async fn has_blob(&self, blob_ref: &BlobRef) -> Result<bool, BlobStoreError> {
            self.blobs.has_blob(blob_ref).await
        }

        async fn stat_blob(&self, blob_ref: &BlobRef) -> Result<BlobInfo, BlobStoreError> {
            self.blobs.stat_blob(blob_ref).await
        }
    }

    #[async_trait]
    impl BlobGraphStore for CountingStore {
        async fn record_blob_edges(&self, edges: Vec<BlobEdge>) -> Result<(), BlobStoreError> {
            self.edges.fetch_add(edges.len() as u64, Ordering::Relaxed);
            let parents = edges.into_iter().map(|edge| edge.parent);
            self.parents.lock().unwrap().extend(parents);
            Ok(())
        }

        async fn parents_with_edges(
            &self,
            parents: &[BlobRef],
            _edge_kind: &str,
        ) -> Result<BTreeSet<BlobRef>, BlobStoreError> {
            let known = self.parents.lock().unwrap();
            Ok(parents
                .iter()
                .filter(|parent| known.contains(parent))
                .cloned()
                .collect())
        }
    }

    fn path(value: &str) -> VfsPath {
        VfsPath::parse(value).unwrap()
    }

    fn file(content: &str) -> VfsFile {
        VfsFile {
            blob_ref: BlobRef::from_bytes(content.as_bytes()),
            size_bytes: content.len() as u64,
            media_type: None,
            executable: false,
        }
    }

    fn put(at: &str, content: &str) -> TreeEdit {
        TreeEdit::file(path(at), file(content))
    }

    async fn edit(
        blobs: &InMemoryBlobStore,
        base: Option<&BlobRef>,
        edits: Vec<TreeEdit>,
    ) -> EditedTree {
        edit_tree(blobs, None, base, edits).await.unwrap()
    }

    async fn paths(blobs: &InMemoryBlobStore, tree: &BlobRef) -> Vec<String> {
        list_tree(blobs, tree)
            .await
            .unwrap()
            .into_iter()
            .map(|(path, entry)| match entry {
                TreeEntry::File(_) => path.to_string(),
                TreeEntry::Directory => format!("{path}/"),
            })
            .collect()
    }

    /// The same tree in the format of older snapshots.
    async fn as_document(blobs: &(impl BlobStore + ?Sized), tree: &BlobRef) -> BlobRef {
        let manifest = read_snapshot_manifest(blobs, tree).await.unwrap();
        blobs
            .put_bytes(serde_json::to_vec(&manifest).unwrap())
            .await
            .unwrap()
    }

    #[tokio::test(flavor = "current_thread")]
    async fn one_changed_file_of_50000_costs_only_the_lists_above_it() {
        let blobs = CountingStore::default();
        let at = |number: usize| {
            path(&format!(
                "/area-{:02}/folder-{:02}/file-{number:05}.txt",
                number / 5_000,
                number / 50 % 100,
            ))
        };
        let edits = (0..50_000)
            .map(|number| TreeEdit::file(at(number), file(&format!("content {number}"))))
            .collect();
        let first = edit_tree(&blobs, Some(&blobs), None, edits).await.unwrap();
        assert_eq!(first.totals.files, 50_000);
        let [reads, _, writes, written_bytes, edges] = blobs.take();
        assert_eq!((reads, writes), (0, 1 + 10 + 1_000));
        assert_eq!(edges, 10 + 1_000 + 50_000);
        println!("first upload: {writes} lists, {written_bytes} bytes, {edges} edges");

        let changed = vec![TreeEdit::file(at(12_345), file("changed"))];
        let second = edit_tree(&blobs, Some(&blobs), Some(&first.snapshot_ref), changed)
            .await
            .unwrap();
        let [reads, read_bytes, writes, written_bytes, edges] = blobs.take();
        println!("one file: {writes} lists, {written_bytes} bytes, {edges} edges");
        assert_eq!((reads, writes), (3, 3));
        assert!(written_bytes < 25_000, "{written_bytes} bytes written");
        assert!(read_bytes < 25_000, "{read_bytes} bytes read");
        assert_eq!(edges, 10 + 100 + 50);

        let differences = diff_trees(
            &blobs,
            Some(&first.snapshot_ref),
            Some(&second.snapshot_ref),
        )
        .await
        .unwrap();
        assert_eq!(
            differences,
            [TreeDifference {
                path: at(12_345),
                left: Some(TreeEntry::File(file("content 12345"))),
                right: Some(TreeEntry::File(file("changed"))),
            }]
        );
        let [reads, ..] = blobs.take();
        assert_eq!(reads, 6, "three lists on each side");

        let entry = lookup_tree_path(&blobs, &second.snapshot_ref, &at(12_345))
            .await
            .unwrap();
        assert_eq!(entry, TreeEntry::File(file("changed")));
        assert_eq!(blobs.take()[0], 3);

        let equal = diff_trees(&blobs, Some(&first.snapshot_ref), Some(&first.snapshot_ref));
        assert_eq!(equal.await.unwrap(), []);
        assert_eq!(blobs.take()[0], 0);
    }

    /// Clients compute refs as well; the tests of the command line have the same ones.
    #[tokio::test(flavor = "current_thread")]
    async fn refs_do_not_change_from_version_to_version() {
        let blobs = InMemoryBlobStore::new();
        let empty = edit(&blobs, None, Vec::new()).await;
        assert_eq!(
            empty.snapshot_ref.as_str(),
            "sha256:011207481456dd15fb8fe31e33e7726a20e28dc1522bbedd20c8974ac67cfd71"
        );
        let mut script = file("#!/bin/sh\n");
        script.executable = true;
        let mut typed = file("a");
        typed.media_type = Some("text/plain".to_owned());
        let small = edit(
            &blobs,
            None,
            vec![
                put("/README.md", "# hello\n"),
                put("/src/lib.rs", "pub fn ok() {}\n"),
                TreeEdit::file(path("/scripts/build.sh"), script),
                TreeEdit::file(path("/typed.txt"), typed),
            ],
        )
        .await;
        assert_eq!(
            small.snapshot_ref.as_str(),
            "sha256:1e7416b70ae98a175cbfe04258a300a83621f29f25186e4f22063161f8f74bfd"
        );
        let names = [
            ("/10", "ten"),
            ("/9", "nine"),
            ("/2/1", "a"),
            ("/2/01", "b"),
            ("/__proto__", "p"),
            ("/constructor/__proto__/x", "p"),
            ("/empty.txt", ""),
            ("/Gr\u{fc}\u{df}e.txt", "composed"),
            ("/Gru\u{308}\u{df}e.txt", "decomposed"),
            ("/\u{65e5}\u{672c}/\u{8a9e}.txt", "wide"),
            ("/\u{1F600}.txt", "outside the basic plane"),
            ("/\u{FF5E}.txt", "sorts before it"),
            ("/quo\"te\\back.txt", "escaped"),
            ("/tab\tline\n\u{1}\u{7f}\u{2028}.txt", "control"),
            ("/..odd", "dots"),
        ];
        let mut edits: Vec<TreeEdit> = names.map(|(path, content)| put(path, content)).into();
        edits.push(TreeEdit::directory(path("/empty/inner")));
        let escaped = edit(&blobs, None, edits).await;
        assert_eq!(
            escaped.snapshot_ref.as_str(),
            "sha256:11a1a33e3cfed2dd3b405f3e27e10a4f2189a2cd3e83aca20cdae8d937050e2f"
        );
        assert_eq!(
            escaped.totals,
            VfsTotals {
                files: 15,
                bytes: 89
            }
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn edits_apply_in_their_order() {
        let blobs = InMemoryBlobStore::new();
        let base = edit(
            &blobs,
            None,
            vec![
                put("/a/b/one", "1"),
                put("/a/two", "2"),
                TreeEdit::directory(path("/empty")),
            ],
        )
        .await;
        assert_eq!(
            paths(&blobs, &base.snapshot_ref).await,
            ["/a/", "/a/b/", "/a/b/one", "/a/two", "/empty/"]
        );

        // An existing folder keeps its contents; removed first, it is empty.
        let kept = edit(
            &blobs,
            Some(&base.snapshot_ref),
            vec![TreeEdit::directory(path("/a/b"))],
        )
        .await;
        assert_eq!(kept, base);
        let emptied = edit(
            &blobs,
            Some(&base.snapshot_ref),
            vec![
                TreeEdit::remove(path("/a")),
                TreeEdit::directory(path("/a")),
            ],
        )
        .await;
        assert_eq!(
            paths(&blobs, &emptied.snapshot_ref).await,
            ["/a/", "/empty/"]
        );
        assert_eq!(emptied.totals, VfsTotals::default());

        // Files and folders take each other's place, also as a parent.
        let swapped = edit(
            &blobs,
            Some(&base.snapshot_ref),
            vec![put("/a/b", "file"), put("/a/two/three/four", "4")],
        )
        .await;
        assert_eq!(
            paths(&blobs, &swapped.snapshot_ref).await,
            [
                "/a/",
                "/a/b",
                "/a/two/",
                "/a/two/three/",
                "/a/two/three/four",
                "/empty/"
            ]
        );
        assert_eq!(swapped.totals, VfsTotals { files: 2, bytes: 5 });

        // Removing what isn't there creates nothing, not even its parents.
        let same = edit(
            &blobs,
            Some(&base.snapshot_ref),
            vec![
                TreeEdit::remove(path("/missing/entry")),
                TreeEdit::remove(path("/a/two/below-a-file")),
                TreeEdit::directory(VfsPath::root()),
            ],
        )
        .await;
        assert_eq!(same, base);

        let nothing = edit(
            &blobs,
            Some(&base.snapshot_ref),
            vec![TreeEdit::remove(VfsPath::root())],
        )
        .await;
        assert_eq!(nothing, edit(&blobs, None, Vec::new()).await);
        assert!(matches!(
            edit_tree(&blobs, None, None, vec![put("/", "x")]).await,
            Err(VfsError::RootFile)
        ));
        let deep = "/x".repeat(MAX_TREE_DEPTH + 1);
        assert!(matches!(
            edit_tree(&blobs, None, None, vec![put(&deep, "x")]).await,
            Err(VfsError::LimitExceeded { limit: "depth", .. })
        ));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn an_editor_sees_its_own_steps_and_moves_folders_as_a_whole() {
        let blobs = CountingStore::default();
        let base = edit_tree(
            &blobs,
            None,
            None,
            vec![
                put("/a/deep/er/one", "1"),
                put("/a/two", "2"),
                put("/b", "b"),
            ],
        )
        .await
        .unwrap()
        .snapshot_ref;
        blobs.take();
        let mut editor = TreeEditor::open(&blobs, Some(&base)).await.unwrap();
        assert_eq!(
            editor.entry(&path("/b")).await.unwrap(),
            Some(TreeEntry::File(file("b")))
        );
        editor
            .move_entry(&path("/a/deep"), &path("/new/place"))
            .await
            .unwrap();
        assert_eq!(blobs.take()[0], 2, "the top list and that of /a");
        assert_eq!(editor.entry(&path("/a/deep")).await.unwrap(), None);
        assert_eq!(editor.entry(&path("/b/below/a/file")).await.unwrap(), None);
        assert_eq!(
            editor.entry(&path("/new/place")).await.unwrap(),
            Some(TreeEntry::Directory)
        );
        // A step inside of the moved folder reads what it needs.
        editor.apply(put("/new/place/er/three", "3")).await.unwrap();
        editor
            .move_entry(&path("/b"), &path("/a/two"))
            .await
            .unwrap();
        for (from, to) in [("/a", "/a/x"), ("/a/two", "/a"), ("/", "/x")] {
            assert!(matches!(
                editor.move_entry(&path(from), &path(to)).await,
                Err(VfsError::MoveIntoItself { .. })
            ));
        }
        assert!(matches!(
            editor.move_entry(&path("/missing"), &path("/x")).await,
            Err(VfsError::NotFound { .. })
        ));
        let edited = editor.store(None).await.unwrap();
        assert_eq!(
            paths(&blobs.blobs, &edited.snapshot_ref).await,
            [
                "/a/",
                "/a/two",
                "/new/",
                "/new/place/",
                "/new/place/er/",
                "/new/place/er/one",
                "/new/place/er/three"
            ]
        );
        assert_eq!(edited.totals, VfsTotals { files: 3, bytes: 3 });

        let mut editor = TreeEditor::open(&blobs, Some(&base)).await.unwrap();
        editor.move_entry(&path("/b"), &path("/c")).await.unwrap();
        editor.move_entry(&path("/c"), &path("/b")).await.unwrap();
        blobs.take();
        assert_eq!(editor.store(None).await.unwrap().snapshot_ref, base);
        assert_eq!(blobs.take()[2], 0, "nothing changed, nothing is written");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn differences_descend_into_folders_that_one_side_lacks() {
        let blobs = InMemoryBlobStore::new();
        let left = edit(
            &blobs,
            None,
            vec![put("/same/x", "x"), put("/turns", "file"), put("/z", "z")],
        )
        .await;
        let right = edit(
            &blobs,
            None,
            vec![
                put("/same/x", "x"),
                put("/turns/into/folder", "f"),
                put("/turns-not", "n"),
                put("/z", "z2"),
            ],
        )
        .await;
        let differences = diff_trees(&blobs, Some(&left.snapshot_ref), Some(&right.snapshot_ref))
            .await
            .unwrap();
        let summary: Vec<_> = differences
            .iter()
            .map(|difference| {
                let kind = |entry: &Option<TreeEntry>| match entry {
                    None => '-',
                    Some(TreeEntry::File(_)) => 'f',
                    Some(TreeEntry::Directory) => 'd',
                };
                (
                    difference.path.as_str(),
                    kind(&difference.left),
                    kind(&difference.right),
                )
            })
            .collect();
        assert_eq!(
            summary,
            [
                ("/turns", 'f', 'd'),
                ("/turns-not", '-', 'f'),
                ("/turns/into", '-', 'd'),
                ("/turns/into/folder", '-', 'f'),
                ("/z", 'f', 'f'),
            ]
        );
        let all = diff_trees(&blobs, Some(&left.snapshot_ref), None)
            .await
            .unwrap();
        assert_eq!(all.len(), 4);
        assert!(all.iter().all(|difference| difference.right.is_none()));
        assert_eq!(diff_trees(&blobs, None, None).await.unwrap(), []);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn lookups_name_what_is_in_their_way() {
        let blobs = InMemoryBlobStore::new();
        let content = blobs.put_bytes(b"text".to_vec()).await.unwrap();
        let tree = edit(
            &blobs,
            None,
            vec![put("/folder/file", "text"), put("/folder/wrong", "four")],
        )
        .await
        .snapshot_ref;
        assert_eq!(content, file("text").blob_ref);

        assert_eq!(
            read_tree_file(&blobs, &tree, &path("/folder/file"))
                .await
                .unwrap(),
            (file("text"), b"text".to_vec())
        );
        assert_eq!(
            lookup_tree_path(&blobs, &tree, &VfsPath::root())
                .await
                .unwrap(),
            TreeEntry::Directory
        );
        assert_eq!(
            list_tree_folder(&blobs, &tree, &VfsPath::root())
                .await
                .unwrap(),
            [("folder".to_owned(), TreeEntry::Directory)]
        );
        assert_eq!(
            list_tree_below(&blobs, &tree, &path("/folder"))
                .await
                .unwrap()
                .len(),
            2
        );
        assert!(matches!(
            lookup_tree_path(&blobs, &tree, &path("/folder/missing/x")).await,
            Err(VfsError::NotFound { path }) if path.as_str() == "/folder/missing"
        ));
        assert!(matches!(
            lookup_tree_path(&blobs, &tree, &path("/folder/file/x")).await,
            Err(VfsError::NotADirectory { path }) if path.as_str() == "/folder/file"
        ));
        assert!(matches!(
            read_tree_file(&blobs, &tree, &path("/folder")).await,
            Err(VfsError::NotAFile { .. })
        ));
        assert!(matches!(
            list_tree_folder(&blobs, &tree, &path("/folder/file")).await,
            Err(VfsError::NotADirectory { .. })
        ));
        assert!(matches!(
            read_tree_file(&blobs, &tree, &path("/folder/wrong")).await,
            Err(VfsError::BlobStore(BlobStoreError::NotFound { .. }))
        ));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_tree_reader_reads_each_list_once() {
        let blobs = Arc::new(CountingStore::default());
        let content = blobs.put_bytes(b"text".to_vec()).await.unwrap();
        let tree = edit_tree(
            blobs.as_ref(),
            None,
            None,
            vec![put("/a/b/one", "text"), put("/a/b/two", "text")],
        )
        .await
        .unwrap()
        .snapshot_ref;
        let document = as_document(blobs.as_ref(), &tree).await;
        blobs.take();
        for (tree, reads) in [(tree, 3), (document, 1)] {
            let reader = TreeReader::new(blobs.clone());
            for _ in 0..3 {
                let listed = reader.list_folder(&tree, &path("/a/b")).await.unwrap();
                assert_eq!(listed.len(), 2);
                let entry = reader.lookup(&tree, &path("/a/b/two")).await.unwrap();
                assert_eq!(entry.file().unwrap().blob_ref, content);
            }
            assert_eq!(blobs.take()[0], reads);
            let (_, bytes) = reader.read_file(&tree, &path("/a/b/one")).await.unwrap();
            assert_eq!(bytes, b"text");
            assert_eq!(blobs.take()[0], 1, "only the content");
        }
    }

    /// A snapshot keeps exactly what is reachable through its edges, so every
    /// ref in a list needs one.
    #[tokio::test(flavor = "current_thread")]
    async fn every_ref_in_a_list_has_an_edge() {
        let blobs = InMemoryBlobStore::new();
        for content in ["1", "2", "3"] {
            blobs.put_bytes(content.as_bytes().to_vec()).await.unwrap();
        }
        let first = edit_tree(
            &blobs,
            Some(&blobs),
            None,
            vec![
                put("/a/one", "1"),
                put("/a/copy", "1"),
                put("/b/c/two", "2"),
            ],
        )
        .await
        .unwrap();
        // The first edit of an old document stores all lists that it still uses.
        let document = as_document(&blobs, &first.snapshot_ref).await;
        let lists: Vec<BlobRef> = blobs.edges().into_iter().map(|edge| edge.parent).collect();
        blobs.delete_blobs(&lists);
        let second = edit_tree(
            &blobs,
            Some(&blobs),
            Some(&document),
            vec![put("/a/three", "3")],
        )
        .await
        .unwrap();

        let edges: HashSet<(BlobRef, BlobRef)> = blobs
            .edges()
            .into_iter()
            .map(|edge| (edge.parent, edge.child))
            .collect();
        let mut expected = HashSet::new();
        let mut lists = vec![second.snapshot_ref.clone()];
        while let Some(list) = lists.pop() {
            let bytes = blobs.read_bytes(&list).await.unwrap();
            if !is_folder_list(&bytes) {
                continue;
            }
            for child in collect_blob_refs(&serde_json::from_slice(&bytes).unwrap()) {
                expected.insert((list.clone(), child.clone()));
                lists.push(child);
            }
        }
        assert_eq!(edges, expected);
        let contents = tree_blobs(&blobs, &second.snapshot_ref).await.unwrap();
        assert_eq!(contents.totals, second.totals);
        assert_eq!((contents.lists.len(), contents.files.len()), (4, 3));
        let described: HashSet<(BlobRef, BlobRef)> = contents
            .edges
            .into_iter()
            .map(|edge| (edge.parent, edge.child))
            .collect();
        assert_eq!(described, expected);
        let contents = tree_blobs(&blobs, &document).await.unwrap();
        assert_eq!(contents.lists, BTreeSet::from([document.clone()]));
        assert_eq!((contents.files.len(), contents.edges.len()), (2, 2));
        assert_eq!(
            paths(&blobs, &second.snapshot_ref).await,
            [
                "/a/", "/a/copy", "/a/one", "/a/three", "/b/", "/b/c/", "/b/c/two"
            ]
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_state_in_the_old_format_is_the_same_tree() {
        let blobs = InMemoryBlobStore::new();
        let tree = edit(
            &blobs,
            None,
            vec![put("/a/one", "1"), TreeEdit::directory(path("/empty"))],
        )
        .await;
        let document = as_document(&blobs, &tree.snapshot_ref).await;
        assert_ne!(document, tree.snapshot_ref);

        assert_eq!(tree_totals(&blobs, &document).await.unwrap(), tree.totals);
        assert_eq!(
            lookup_tree_path(&blobs, &document, &path("/a/one"))
                .await
                .unwrap(),
            TreeEntry::File(file("1"))
        );
        assert_eq!(
            list_tree(&blobs, &document).await.unwrap(),
            list_tree(&blobs, &tree.snapshot_ref).await.unwrap()
        );
        assert_eq!(
            diff_trees(&blobs, Some(&document), Some(&tree.snapshot_ref))
                .await
                .unwrap(),
            []
        );

        // Without a change it stays what it is, with one it becomes lists.
        let unchanged = edit(&blobs, Some(&document), vec![put("/a/one", "1")]).await;
        assert_eq!(unchanged.snapshot_ref, document);
        let changed = edit(&blobs, Some(&document), vec![put("/two", "2")]).await;
        assert_eq!(
            changed,
            edit(&blobs, Some(&tree.snapshot_ref), vec![put("/two", "2")]).await
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn lists_that_somebody_else_wrote_are_not_trusted() {
        let blobs = InMemoryBlobStore::new();
        let store = async |entries: serde_json::Value| {
            let bytes = format!(
                r#"{{"schema_version":"{FOLDER_LIST_SCHEMA_VERSION}","entries":{entries}}}"#
            );
            blobs.put_bytes(bytes.into_bytes()).await.unwrap()
        };
        let empty = store(serde_json::json!({})).await;
        assert_eq!(list_tree(&blobs, &empty).await.unwrap(), []);

        for name in ["", ".", "..", "a/b", "a\0b"] {
            let list = store(
                serde_json::json!({name: {"folder": {"ref": empty, "files": 0, "bytes": 0}}}),
            )
            .await;
            assert!(list_tree(&blobs, &list).await.is_err(), "{name:?}");
        }
        let wrong_totals =
            store(serde_json::json!({"a": {"folder": {"ref": empty, "files": 1, "bytes": 0}}}))
                .await;
        assert!(matches!(
            list_tree(&blobs, &wrong_totals).await,
            Err(VfsError::InvalidManifest { .. })
        ));

        // A few small lists that describe 100^5 folders.
        let mut list = empty;
        for _ in 0..5 {
            let entries: serde_json::Map<_, _> = (0..100)
                .map(|number| {
                    let folder = serde_json::json!({"ref": list, "files": 0, "bytes": 0});
                    (number.to_string(), serde_json::json!({"folder": folder}))
                })
                .collect();
            list = store(entries.into()).await;
        }
        assert!(matches!(
            list_tree(&blobs, &list).await,
            Err(VfsError::LimitExceeded {
                limit: "listing_bytes",
                ..
            })
        ));
    }

    /// Bytes as anybody can store them, without the edges that a list needs.
    async fn raw_list(blobs: &InMemoryBlobStore, entries: serde_json::Value) -> BlobRef {
        let bytes =
            format!(r#"{{"schema_version":"{FOLDER_LIST_SCHEMA_VERSION}","entries":{entries}}}"#);
        blobs.put_bytes(bytes.into_bytes()).await.unwrap()
    }

    fn raw_folder(list: &BlobRef, files: u64, bytes: u64) -> serde_json::Value {
        serde_json::json!({"folder": {"ref": list, "files": files, "bytes": bytes}})
    }

    /// Three small lists that describe 10,000 files with paths of 40,000 bytes.
    #[tokio::test(flavor = "current_thread")]
    async fn a_listing_has_a_bounded_size() {
        let blobs = InMemoryBlobStore::new();
        let empty = file("");
        let files: serde_json::Map<_, _> = (0..100)
            .map(|number| {
                let file = serde_json::json!({"ref": empty.blob_ref, "size": 0});
                (number.to_string(), serde_json::json!({"file": file}))
            })
            .collect();
        let files = raw_list(&blobs, files.into()).await;
        let folders: serde_json::Map<_, _> = (0..100)
            .map(|number| (number.to_string(), raw_folder(&files, 100, 0)))
            .collect();
        let folders = raw_list(&blobs, folders.into()).await;
        let top = raw_list(
            &blobs,
            serde_json::json!({ "x".repeat(40_000): raw_folder(&folders, 10_000, 0) }),
        )
        .await;
        for result in [
            list_tree(&blobs, &top).await.map(drop),
            diff_trees(&blobs, None, Some(&top)).await.map(drop),
            read_snapshot_manifest(&blobs, &top).await.map(drop),
        ] {
            assert!(matches!(
                result,
                Err(VfsError::LimitExceeded {
                    limit: "listing_bytes",
                    ..
                })
            ));
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_tree_from_outside_is_checked_and_gets_its_edges() {
        let blobs = InMemoryBlobStore::new();
        let content = blobs.put_bytes(b"one".to_vec()).await.unwrap();
        // The same tree as this one, whose lists somebody computed himself.
        let twin = InMemoryBlobStore::new();
        let expected = edit(
            &twin,
            None,
            vec![put("/a/b/one", "one"), put("/two", "one")],
        )
        .await;
        for list in twin.blob_refs() {
            blobs
                .put_bytes(twin.read_bytes(&list).await.unwrap())
                .await
                .unwrap();
        }
        assert_eq!(blobs.edges(), []);
        let totals = admit_tree(&blobs, &blobs, &expected.snapshot_ref)
            .await
            .unwrap();
        assert_eq!(totals, expected.totals);
        let contents = tree_blobs(&blobs, &expected.snapshot_ref).await.unwrap();
        let recorded: HashSet<BlobEdge> = blobs.edges().into_iter().collect();
        assert_eq!(recorded, contents.edges.into_iter().collect());
        assert!(contents.files.contains_key(&content));

        // Old documents as well.
        let document = as_document(&blobs, &expected.snapshot_ref).await;
        admit_tree(&blobs, &blobs, &document).await.unwrap();
        assert!(
            blobs
                .edges()
                .iter()
                .any(|edge| edge.parent == document && edge.child == content)
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn new_paths_have_limits_and_old_ones_stay_readable() {
        let name = "n".repeat(MAX_NAME_BYTES);
        let long = format!("{name}n");
        assert!(check_new_path(&path(&name)).is_ok());
        assert!(check_new_path(&path(&long)).is_err());
        let longest = [name.as_str(); 16].join("/");
        assert_eq!(longest.len(), MAX_PATH_BYTES - 1);
        assert!(check_new_path(&path(&longest)).is_ok());
        assert!(check_new_path(&path(&format!("{longest}/n"))).is_err());

        // A document from before, also when it is edited, renamed or attached.
        let blobs = InMemoryBlobStore::new();
        blobs.put_bytes(b"old".to_vec()).await.unwrap();
        let old = edit(&blobs, None, vec![put(&format!("/{long}/file"), "old")]).await;
        let document = as_document(&blobs, &old.snapshot_ref).await;
        assert_eq!(
            admit_tree(&blobs, &blobs, &document).await.unwrap(),
            old.totals
        );
        let edited = edit(&blobs, Some(&document), vec![put("/new", "new")]).await;
        assert_eq!(
            list_tree(&blobs, &edited.snapshot_ref).await.unwrap().len(),
            3
        );
        let manifest = read_snapshot_manifest(&blobs, &document).await.unwrap();
        assert!(
            commit_snapshot_manifest(&blobs, None, &manifest)
                .await
                .is_err()
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_move_checks_the_paths_of_everything_in_it() {
        let blobs = InMemoryBlobStore::new();
        let name = "n".repeat(MAX_NAME_BYTES);
        let long = [name.as_str(); 15].join("/");
        let tree = edit(&blobs, None, vec![put(&format!("/a/{long}/file"), "x")]).await;
        let mut editor = TreeEditor::open(&blobs, Some(&tree.snapshot_ref))
            .await
            .unwrap();
        // Everything below takes 3,845 bytes.
        let (from, near) = (path("/a"), path("/b"));
        let (fits, far) = (path(&"f".repeat(250)), path(&"f".repeat(252)));
        editor.check_move(&from, &near).await.unwrap();
        editor.check_move(&from, &fits).await.unwrap();
        assert!(editor.check_move(&from, &far).await.is_err());
        // The same if a part of it is being edited.
        editor
            .apply(put(&format!("/a/{long}/other"), "x"))
            .await
            .unwrap();
        editor.check_move(&from, &fits).await.unwrap();
        assert!(editor.check_move(&from, &far).await.is_err());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_checked_tree_costs_one_list_and_a_changed_one_only_what_is_new() {
        let blobs = CountingStore::default();
        let content = blobs.put_bytes(b"x".to_vec()).await.unwrap();
        let edits = (0..1_000)
            .map(|number| put(&format!("/f{}/{number}", number / 50), "x"))
            .collect();
        let tree = edit_tree(&blobs, Some(&blobs), None, edits).await.unwrap();
        blobs.take();
        let totals = admit_tree(&blobs, &blobs, &tree.snapshot_ref)
            .await
            .unwrap();
        assert_eq!(totals, tree.totals);
        let [reads, _, _, _, edges] = blobs.take();
        assert_eq!((reads, edges), (1, 0));

        // Somebody computes the lists of one change himself.
        let changed = vec![put("/f3/new", "x")];
        let changed = edit_tree(&blobs, None, Some(&tree.snapshot_ref), changed)
            .await
            .unwrap();
        blobs.take();
        admit_tree(&blobs, &blobs, &changed.snapshot_ref)
            .await
            .unwrap();
        let [reads, _, _, _, edges] = blobs.take();
        // Lists that are known already are read for their totals, not followed.
        assert_eq!(reads, 1 + 20);
        // Its top list has 20 folders. All files of /f3 are the same blob.
        assert_eq!(edges, 20 + 1);
        assert_eq!(content, file("x").blob_ref);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_tree_from_outside_that_is_not_whole_is_refused() {
        let blobs = InMemoryBlobStore::new();
        let one = blobs.put_bytes(b"one".to_vec()).await.unwrap();
        let missing = BlobRef::from_bytes(b"missing");
        let listed = |content: &BlobRef, size: u64| serde_json::json!({"file": {"ref": content, "size": size}});
        let good = raw_list(&blobs, serde_json::json!({"one": listed(&one, 3)})).await;
        let long_name = "n".repeat(256);
        let mut deep = good.clone();
        for _ in 0..=MAX_TREE_DEPTH {
            deep = raw_list(&blobs, serde_json::json!({"d": raw_folder(&deep, 1, 3)})).await;
        }
        let mut long_path = good.clone();
        for _ in 0..17 {
            long_path = raw_list(
                &blobs,
                serde_json::json!({"n".repeat(255): raw_folder(&long_path, 1, 3)}),
            )
            .await;
        }
        for (what, tree) in [
            ("missing", missing.clone()),
            (
                "content",
                raw_list(&blobs, serde_json::json!({"a": listed(&missing, 3)})).await,
            ),
            (
                "size",
                raw_list(&blobs, serde_json::json!({"a": listed(&one, 4)})).await,
            ),
            (
                "list",
                raw_list(&blobs, serde_json::json!({"a": raw_folder(&missing, 0, 0)})).await,
            ),
            (
                "totals",
                raw_list(&blobs, serde_json::json!({"a": raw_folder(&good, 2, 3)})).await,
            ),
            (
                "no list",
                raw_list(&blobs, serde_json::json!({"a": raw_folder(&one, 0, 0)})).await,
            ),
            (
                "name",
                raw_list(&blobs, serde_json::json!({ long_name: listed(&one, 3) })).await,
            ),
            ("depth", deep),
            ("path", long_path),
            (
                "spelling",
                blobs
                    .put_bytes(
                        format!(
                            r#"{{"schema_version":"{FOLDER_LIST_SCHEMA_VERSION}", "entries":{{}}}}"#
                        )
                        .into_bytes(),
                    )
                    .await
                    .unwrap(),
            ),
        ] {
            assert!(admit_tree(&blobs, &blobs, &tree).await.is_err(), "{what}");
            assert!(
                !blobs.edges().iter().any(|edge| edge.parent == tree),
                "{what}"
            );
        }
        admit_tree(&blobs, &blobs, &good).await.unwrap();
    }

    /// A list may only look checked if everything below it is, also when the
    /// process ends in the middle.
    #[tokio::test(flavor = "current_thread")]
    async fn edges_are_recorded_from_the_bottom_up() {
        #[derive(Default)]
        struct Recorder(Mutex<Vec<Vec<BlobEdge>>>);
        #[async_trait]
        impl BlobGraphStore for Recorder {
            async fn record_blob_edges(&self, edges: Vec<BlobEdge>) -> Result<(), BlobStoreError> {
                self.0.lock().unwrap().push(edges);
                Ok(())
            }
        }
        let blobs = InMemoryBlobStore::new();
        let edits = (0..12_000)
            .map(|number| {
                put(
                    &format!("/{}/{}/{number}", number % 7, number % 3),
                    &format!("{number}"),
                )
            })
            .collect();
        let tree = edit(&blobs, None, edits).await.snapshot_ref;
        let document = as_document(&blobs, &tree).await;
        let manifest = read_snapshot_manifest(&blobs, &tree).await.unwrap();

        let mut recorders = [Recorder::default(), Recorder::default()];
        let [edited, committed] = &recorders;
        edit_tree(
            &blobs,
            Some(edited),
            Some(&document),
            vec![put("/0/0/new", "x")],
        )
        .await
        .unwrap();
        commit_snapshot_manifest(&blobs, Some(committed), &manifest)
            .await
            .unwrap();
        for recorder in &mut recorders {
            let calls = std::mem::take(recorder.0.get_mut().unwrap());
            assert!(calls.len() > 1);
            let lists: HashSet<BlobRef> = calls
                .iter()
                .flatten()
                .map(|edge| edge.parent.clone())
                .collect();
            let mut complete = HashSet::new();
            for call in calls {
                for edge in &call {
                    assert!(!complete.contains(&edge.parent), "a list is in one call");
                    let here = call.iter().any(|other| other.parent == edge.child);
                    assert!(
                        !lists.contains(&edge.child) || here || complete.contains(&edge.child),
                        "a list comes after those below it"
                    );
                }
                complete.extend(call.into_iter().map(|edge| edge.parent));
            }
        }
    }

    /// Small deterministic pseudo-random numbers.
    struct Random(u64);

    impl Random {
        fn below(&mut self, limit: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % limit as u64) as usize
        }
    }

    type Model = BTreeMap<VfsPath, TreeEntry>;

    fn apply_to_model(model: &mut Model, edit: &TreeEdit) {
        let mut parent = edit.path.parent();
        let old = model.get(&edit.path).cloned();
        if edit.entry != Some(TreeEntry::Directory) || old != Some(TreeEntry::Directory) {
            model.retain(|path, _| !path.starts_with(&edit.path));
        }
        if let Some(entry) = &edit.entry {
            model.insert(edit.path.clone(), entry.clone());
            while let Some(folder) = parent.filter(|folder| !folder.is_root()) {
                parent = folder.parent();
                model.insert(folder, TreeEntry::Directory);
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn random_edits_and_differences_agree_with_a_flat_model() {
        for seed in 1..=60 {
            let mut random = Random(seed);
            let blobs = InMemoryBlobStore::new();
            let mut model = Model::new();
            let mut tree: Option<BlobRef> = None;
            let mut earlier: Vec<(Option<BlobRef>, Model)> = vec![(None, Model::new())];
            for _ in 0..12 {
                let edits: Vec<TreeEdit> = (0..random.below(6))
                    .map(|_| {
                        let names = ["a", "a-b", "b", "c"];
                        let at: String = (0..=random.below(4))
                            .map(|_| format!("/{}", names[random.below(names.len())]))
                            .collect();
                        let entry = match random.below(5) {
                            0 | 1 => None,
                            2 => Some(TreeEntry::Directory),
                            _ => Some(TreeEntry::File(file(&random.below(3).to_string()))),
                        };
                        TreeEdit {
                            path: path(&at),
                            entry,
                        }
                    })
                    .collect();
                for edit in &edits {
                    apply_to_model(&mut model, edit);
                }
                let edited = edit(&blobs, tree.as_ref(), edits).await;

                let listed = list_tree(&blobs, &edited.snapshot_ref).await.unwrap();
                assert_eq!(listed, model.clone().into_iter().collect::<Vec<_>>());
                assert_eq!(
                    edited.totals.files,
                    model.values().filter(|entry| !entry.is_directory()).count() as u64
                );
                // The way to a state leaves no trace in its hash.
                let manifest = read_snapshot_manifest(&blobs, &edited.snapshot_ref)
                    .await
                    .unwrap();
                let direct = commit_snapshot_manifest(&blobs, None, &manifest)
                    .await
                    .unwrap();
                let document = as_document(&blobs, &edited.snapshot_ref).await;
                if tree.as_ref() != Some(&edited.snapshot_ref) {
                    assert_eq!(direct, edited);
                }

                for (other, other_model) in &earlier {
                    let mut expected = Vec::new();
                    let all: BTreeSet<&VfsPath> = other_model.keys().chain(model.keys()).collect();
                    for path in all {
                        let (left, right) = (other_model.get(path), model.get(path));
                        if left != right {
                            expected.push(TreeDifference {
                                path: path.clone(),
                                left: left.cloned(),
                                right: right.cloned(),
                            });
                        }
                    }
                    for right in [&edited.snapshot_ref, &document] {
                        let differences = diff_trees(&blobs, other.as_ref(), Some(right))
                            .await
                            .unwrap();
                        assert_eq!(differences, expected);
                    }
                }
                // Sometimes go on from the old format.
                let next = if random.below(4) == 0 {
                    document
                } else {
                    edited.snapshot_ref
                };
                earlier.push((Some(next.clone()), model.clone()));
                tree = Some(next);
            }
        }
    }
}
