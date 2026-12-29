//! One entry of a folder, as both sides describe it.

use environment_protocol::{data::fs::TreeContent, paths::ContentDigest};
use harness::BlobRef;
use vfs::{TreeEntry, VfsFile};

/// What is at a path. `None` in an `Option<Entry>` is nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Entry {
    Directory,
    File(File),
}

/// One version of a file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct File {
    pub digest: ContentDigest,
    pub size_bytes: u64,
    pub executable: bool,
}

impl Entry {
    pub fn file(self) -> Option<File> {
        match self {
            Self::File(file) => Some(file),
            Self::Directory => None,
        }
    }

    /// `None` for a file without a digest, which breaks the protocol.
    pub(crate) fn from_machine(content: &TreeContent) -> Option<Self> {
        match content {
            TreeContent::Directory {} => Some(Self::Directory),
            TreeContent::File {
                size_bytes,
                executable,
                digest,
            } => Some(Self::File(File {
                digest: (*digest)?,
                size_bytes: *size_bytes,
                executable: *executable,
            })),
        }
    }

    pub(crate) fn to_machine(self) -> TreeContent {
        match self {
            Self::Directory => TreeContent::Directory {},
            Self::File(file) => TreeContent::File {
                size_bytes: file.size_bytes,
                executable: file.executable,
                digest: Some(file.digest),
            },
        }
    }

    pub(crate) fn from_tree(entry: &TreeEntry) -> Self {
        match entry {
            TreeEntry::Directory => Self::Directory,
            TreeEntry::File(file) => Self::File(File {
                digest: digest_of(&file.blob_ref),
                size_bytes: file.size_bytes,
                executable: file.executable,
            }),
        }
    }

    pub(crate) fn to_tree(self, media_type: Option<String>) -> TreeEntry {
        match self {
            Self::Directory => TreeEntry::Directory,
            Self::File(file) => TreeEntry::File(VfsFile {
                blob_ref: blob_of(&file.digest),
                size_bytes: file.size_bytes,
                media_type,
                executable: file.executable,
            }),
        }
    }
}

/// The folders above `path`, the closest first.
pub(crate) fn parents(path: &str) -> impl Iterator<Item = &str> {
    std::iter::successors(path.rsplit_once('/'), |(parent, _)| parent.rsplit_once('/'))
        .map(|(parent, _)| parent)
}

fn digest_of(blob_ref: &BlobRef) -> ContentDigest {
    ContentDigest::parse(blob_ref.as_str()).expect("a blob ref is a sha256 digest")
}

pub(crate) fn blob_of(digest: &ContentDigest) -> BlobRef {
    BlobRef::parse(digest.to_string()).expect("a content digest is a blob ref")
}
