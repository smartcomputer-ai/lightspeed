//! Limits of what comes in from outside, and the check of whole trees.
//!
//! Anybody can store bytes and name them as a snapshot. Trees that this crate
//! writes are known to be whole, and so is everything that shares their lists.

use super::*;

/// Longest name of an entry. Hardly any file system can store more.
pub const MAX_NAME_BYTES: usize = 255;
/// Longest path of an entry, without the slash at its start. The protocol of
/// environments has the same limit.
pub const MAX_PATH_BYTES: usize = 4_096;
/// Largest list, or document, that is read from somebody else.
pub const MAX_LIST_BYTES: u64 = 64 * 1024 * 1024;
/// What the lists of one tree from outside may have together.
const MAX_LISTS_BYTES: u64 = 256 * 1024 * 1024;

/// Whether a new entry may have this path. Older trees can have longer ones, which
/// stay readable, so only whoever adds an entry asks.
pub fn check_new_path(path: &VfsPath) -> Result<(), VfsError> {
    let mut place = Place::default();
    for name in path.components() {
        check_name(name)?;
        place = place.below(name.len());
        place.check()?;
    }
    Ok(())
}

/// The same for every entry of a tree in memory.
pub(crate) fn check_new_directory(directory: &VfsDirectory) -> Result<(), VfsError> {
    let mut directories = vec![(directory, Place::default())];
    while let Some((directory, place)) = directories.pop() {
        for (name, entry) in &directory.entries {
            check_name(name)?;
            let place = place.below(name.len());
            place.check()?;
            if let VfsEntry::Directory(directory) = entry {
                directories.push((directory, place));
            }
        }
    }
    Ok(())
}

fn check_name(name: &str) -> Result<(), VfsError> {
    limit("name_bytes", name.len() as u64, MAX_NAME_BYTES as u64)
}

pub(super) fn limit(limit: &'static str, value: u64, max: u64) -> Result<(), VfsError> {
    if value > max {
        return Err(VfsError::LimitExceeded { limit, value, max });
    }
    Ok(())
}

/// How long and how deep a path is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Place {
    bytes: usize,
    depth: usize,
}

impl Place {
    pub(super) fn of(path: &VfsPath) -> Self {
        Self {
            bytes: path.as_str().len() - 1,
            depth: path.depth(),
        }
    }

    pub(super) fn exceeds(self, other: Self) -> bool {
        self.bytes > other.bytes || self.depth > other.depth
    }

    pub(super) fn below(self, name_bytes: usize) -> Self {
        let slash = usize::from(self.depth > 0);
        Self {
            bytes: self.bytes + slash + name_bytes,
            depth: self.depth + 1,
        }
    }

    /// At least as long and as deep as both.
    fn max(self, other: Self) -> Self {
        Self {
            bytes: self.bytes.max(other.bytes),
            depth: self.depth.max(other.depth),
        }
    }

    pub(super) fn add_to(self, folders: &mut BTreeMap<FolderRef, Self>, folder: &FolderRef) {
        folders
            .entry(folder.clone())
            .and_modify(|known| *known = known.max(self))
            .or_insert(self);
    }

    pub(super) fn check(self) -> Result<(), VfsError> {
        limit("path_bytes", self.bytes as u64, MAX_PATH_BYTES as u64)?;
        limit("depth", self.depth as u64, MAX_TREE_DEPTH as u64)
    }
}

/// What a list means for the paths below it, however often it occurs.
struct Shape {
    longest_name: usize,
    /// Each folder once, with the longest name that it has here.
    folders: BTreeMap<FolderRef, usize>,
}

impl Shape {
    fn of(list: &FolderList) -> Self {
        let mut shape = Self {
            longest_name: 0,
            folders: BTreeMap::new(),
        };
        for (name, entry) in &list.entries {
            shape.longest_name = shape.longest_name.max(name.len());
            if let ListEntry::Folder(folder) = entry {
                let longest = shape.folders.entry(folder.clone()).or_default();
                *longest = (*longest).max(name.len());
            }
        }
        shape
    }

    /// Check the entries of a folder at `place`, and add its folders to `below`.
    fn follow(&self, place: Place, below: &mut BTreeMap<FolderRef, Place>) -> Result<(), VfsError> {
        if self.longest_name > 0 {
            place.below(self.longest_name).check()?;
        }
        for (folder, name_bytes) in &self.folders {
            place.below(*name_bytes).add_to(below, folder);
        }
        Ok(())
    }
}

/// Fail if an entry below these folders has too long a path there.
pub(super) async fn check_places_below<B: BlobStore + ?Sized>(
    lists: &ListReader<'_, B>,
    mut level: BTreeMap<FolderRef, Place>,
) -> Result<(), VfsError> {
    let mut shapes: BTreeMap<BlobRef, Shape> = BTreeMap::new();
    while !level.is_empty() {
        let new: Vec<&FolderRef> = level
            .keys()
            .filter(|folder| !shapes.contains_key(&folder.list_ref))
            .collect();
        let read = lists.read(&new).await?;
        for (folder, list) in new.into_iter().zip(read) {
            shapes.insert(folder.list_ref.clone(), Shape::of(&list));
        }
        let mut below = BTreeMap::new();
        for (folder, place) in &level {
            if let Some(shape) = shapes.get(&folder.list_ref) {
                shape.follow(*place, &mut below)?;
            }
        }
        level = below;
    }
    Ok(())
}

/// Accept a tree that somebody names from outside: check it and record its edges,
/// so that everything it needs exists and stays as long as it does.
///
/// A list with edges was checked before, or written by this crate. If the top list
/// has them, that is all. In any other tree, such lists aren't followed.
///
/// A document can't describe more than it holds, and those from before may have long
/// names. So only its files are checked.
pub async fn admit_tree(
    blobs: &(impl BlobStore + ?Sized),
    blob_graph: &dyn BlobGraphStore,
    tree: &BlobRef,
) -> Result<VfsTotals, VfsError> {
    let mut lists = ListReader::new(blobs);
    check_list_sizes(&blobs.retain_blobs(std::slice::from_ref(tree)).await?)?;
    let top = lists.open(tree).await?;
    let mut files = BTreeMap::new();
    if top.list_ref != *tree {
        for list in lists.unstored.iter().flat_map(|lists| lists.values()) {
            collect_files(list, &mut files)?;
        }
        check_files(blobs, &files).await?;
        let refs: Vec<BlobRef> = files.into_keys().collect();
        for refs in refs.chunks(EDGE_BATCH) {
            record_contains_edges(Some(blob_graph), tree, refs.iter().cloned()).await?;
        }
        return Ok(top.totals());
    }
    let checked = blob_graph
        .parents_with_edges(std::slice::from_ref(tree), LISTED)
        .await?;
    if !checked.contains(tree) {
        let new = check_lists(&lists, blob_graph, &top, &mut files).await?;
        check_files(blobs, &files).await?;
        new.record_edges(blob_graph).await?;
    }
    Ok(top.totals())
}

/// Check all lists that have no edges yet, and return them. Their files are added to
/// `files`.
async fn check_lists<B: BlobStore + ?Sized>(
    lists: &ListReader<'_, B>,
    blob_graph: &dyn BlobGraphStore,
    top: &FolderRef,
    files: &mut BTreeMap<BlobRef, u64>,
) -> Result<NewLists, VfsError> {
    let mut new = NewLists::default();
    let mut shapes: BTreeMap<BlobRef, Shape> = BTreeMap::new();
    let mut checked = BTreeSet::new();
    let mut read_bytes = 0;
    let mut level = BTreeMap::from([(top.clone(), Place::default())]);
    while !level.is_empty() {
        let unseen: BTreeSet<&BlobRef> = level
            .keys()
            .map(|folder| &folder.list_ref)
            .filter(|list| !shapes.contains_key(*list) && !checked.contains(*list))
            .collect();
        let unseen: Vec<BlobRef> = unseen.into_iter().cloned().collect();
        let sizes = lists.blobs.retain_blobs(&unseen).await?;
        check_list_sizes(&sizes)?;
        read_bytes += sizes.iter().sum::<u64>();
        limit("lists_bytes", read_bytes, MAX_LISTS_BYTES)?;
        checked.extend(blob_graph.parents_with_edges(&unseen, LISTED).await?);

        // Reading a list compares its totals with what the folder says, so a checked
        // one is read as well.
        let folders: Vec<&FolderRef> = level.keys().filter(|folder| !new.has(folder)).collect();
        for (folder, list) in folders.iter().zip(lists.read(&folders).await?) {
            if checked.contains(&folder.list_ref) {
                continue;
            }
            for name in list.entries.keys() {
                check_name(name)?;
            }
            collect_files(&list, files)?;
            // The same tree must always have the same ref.
            if new.add(&list)?.list_ref != folder.list_ref {
                return Err(invalid(format!(
                    "list {} is not spelled as lists are",
                    folder.list_ref
                )));
            }
            shapes.insert(folder.list_ref.clone(), Shape::of(&list));
        }
        let mut below = BTreeMap::new();
        for (folder, place) in &level {
            if let Some(shape) = shapes.get(&folder.list_ref) {
                shape.follow(*place, &mut below)?;
            }
        }
        level = below;
    }
    Ok(new)
}

fn collect_files(list: &FolderList, files: &mut BTreeMap<BlobRef, u64>) -> Result<(), VfsError> {
    for entry in list.entries.values() {
        if let ListEntry::File(file) = entry {
            let size = *files.entry(file.blob_ref.clone()).or_insert(file.size);
            if size != file.size {
                return Err(conflicting_sizes(&file.blob_ref, size, file.size));
            }
        }
    }
    Ok(())
}

/// Files have to be stored, with the size that their list says.
async fn check_files(
    blobs: &(impl BlobStore + ?Sized),
    files: &BTreeMap<BlobRef, u64>,
) -> Result<(), VfsError> {
    let refs: Vec<BlobRef> = files.keys().cloned().collect();
    for ((blob_ref, size), stored) in files.iter().zip(blobs.retain_blobs(&refs).await?) {
        if *size != stored {
            return Err(conflicting_sizes(blob_ref, *size, stored));
        }
    }
    Ok(())
}

fn check_list_sizes(sizes: &[u64]) -> Result<(), VfsError> {
    let largest = sizes.iter().copied().max().unwrap_or_default();
    limit("list_bytes", largest, MAX_LIST_BYTES)
}
