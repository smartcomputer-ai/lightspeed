//! Changes from the runtime, made on the disk and in the common state.
//!
//! A new content is written next to its target first, and then renamed over
//! it. That happens for many files at a time, in this order:
//!
//! 1. write the contents, on several threads, and wait until they are on the
//!    disk;
//! 2. note in the index which file will be renamed to where;
//! 3. rename them, on several threads as well, and wait until the directories
//!    are on the disk;
//! 4. store the new common states, and drop the notes.
//!
//! After a stop anywhere in between, [`recover`] finds out from the notes which
//! files were renamed. So the common state is never ahead of the disk, which
//! would look as if somebody had changed a file back, and a file is never empty
//! after a loss of power. For the same reason, a file that the workspace took
//! from here is flushed too before it is common.
//!
//! Directories and removals need no note. If their common state is missing,
//! the machine has done by itself what the runtime wanted.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    io::{self, Read, Write},
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

use environment_protocol::{
    data::{
        folder::{ExpectedEntry, FolderAccess, FolderChange, NotApplied, NotAppliedReason},
        fs::FileKind,
    },
    error::ProtocolError,
    paths::ContentDigest,
};
use sha2::{Digest as _, Sha256};

use super::{
    compare::{Found, MAX_NAME_BYTES, Opener, STAGE_PREFIX, executable, join, split},
    index::{Content, Index, Intent, Mark, Record, Row, Seen, Stamp},
    received::{OpenedContent, Received, ReceivedContent},
    spelling::{Alias, Names},
    storage_error,
};
use crate::filesystem::{
    DEFAULT_DIRECTORY_MODE, DEFAULT_FILE_MODE, Directory, EntryStat, PRIVATE_FILE_MODE, RenameMode,
    flush_file, is_not_directory, set_mode, utf8_name, with_execute_bits,
};

/// Files and bytes that are renamed together.
const BATCH_FILES: usize = 4000;
const BATCH_BYTES: u64 = 64 * 1024 * 1024;
/// So many files are flushed one by one, and more by flushing the filesystem.
const SINGLE_FLUSHES: usize = 32;
/// Threads that write and rename files.
const MAX_WRITERS: usize = 8;
/// Files that a thread flushes at a time.
const FLUSHES_PER_TURN: usize = 16;
/// So much of one directory is written by one thread, before another one helps:
/// two that make entries in the same directory wait for each other.
const TURN_BYTES: u64 = 4 * 1024 * 1024;

/// Where a test can stop the daemon.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Step {
    Staged,
    Noted,
    Renamed,
    AllRenamed,
    /// What the common state is about to say is on the disk.
    Flushed {
        files: usize,
        directories: usize,
    },
    Stored,
    Removed,
    MadeDirectory,
}

pub(super) type StepHook<'a> = &'a (dyn Fn(Step) -> Result<(), ProtocolError> + Sync);

/// Why a change is not made.
struct Refusal {
    reason: NotAppliedReason,
    message: Option<String>,
}

impl Refusal {
    fn changed(message: impl Into<String>) -> Failure {
        Self::because(NotAppliedReason::Changed, message)
    }

    fn refused(message: impl Into<String>) -> Failure {
        Self::because(NotAppliedReason::Refused, message)
    }

    fn because(reason: NotAppliedReason, message: impl Into<String>) -> Failure {
        Failure::Refusal(Self {
            reason,
            message: Some(message.into()),
        })
    }
}

enum Failure {
    /// This change is not made, others can be.
    Refusal(Refusal),
    /// The daemon cannot go on.
    Fatal(ProtocolError),
}

impl From<ProtocolError> for Failure {
    fn from(error: ProtocolError) -> Self {
        Self::Fatal(error)
    }
}

impl From<rusqlite::Error> for Failure {
    fn from(error: rusqlite::Error) -> Self {
        Self::Fatal(storage_error(error))
    }
}

/// What is at a place now.
struct Current {
    content: Option<Content>,
    /// `lstat` of what is there, also of a link that counts as nothing.
    stat: Option<EntryStat>,
    seen: Option<Seen>,
    /// There is a file, but none that the caller has asked for.
    other: bool,
}

/// A file that is written with the next ones, and then renamed.
struct Pending {
    change: usize,
    path: String,
    staged: String,
    target: Content,
    /// What was at the place.
    replaces: Option<EntryStat>,
    source: Source,
    /// The file next to its place, once it is written.
    written: Option<EntryStat>,
}

/// Where the content of a file is.
enum Source {
    Nothing,
    Received(ReceivedContent),
    /// Another file in the folder.
    Folder(String),
}

pub(super) struct Applier<'a> {
    pub index: &'a mut Index,
    pub received: &'a mut Received,
    pub record: &'a mut Record,
    pub root: &'a Directory,
    /// Digests the runtime does not send because the folder has them.
    pub claimed: &'a HashSet<ContentDigest>,
    /// Entries that could not be compared: nobody knows what is in them.
    pub held: &'a HashSet<String>,
    /// Contents that a file of the folder should have and did not.
    pub uncopyable: &'a mut HashSet<ContentDigest>,
    /// Received contents that are in the folder now.
    pub used: Vec<ContentDigest>,
    /// Names that differ only in upper and lower case are one here.
    pub ignores_case: bool,
    pub step: StepHook<'a>,
}

struct Run<'a, 'b> {
    folder: &'a mut Applier<'b>,
    opener: Opener<'b>,
    root_device: u64,
    /// Entries with a common state.
    common: u32,
    /// Rows that are not stored yet.
    rows: BTreeMap<String, Row>,
    /// A directory that is one in the common state, as are those around it.
    within: Option<String>,
    pending: Vec<Pending>,
    pending_bytes: u64,
    /// Places of `pending`, without the difference of case.
    places: BTreeSet<String>,
    /// Files of the folder that `pending` copies.
    copied: HashSet<String>,
    /// Directories whose entries changed.
    directories: BTreeSet<String>,
    /// Files of the machine that become the common state as they are.
    adopted: Vec<String>,
    names: Names,
    /// Files in the folder by their content, for the targets of this request.
    sources: HashMap<ContentDigest, String>,
    not_applied: Vec<NotApplied>,
}

impl<'b> Applier<'b> {
    pub fn apply(&mut self, changes: &[FolderChange]) -> Result<Vec<NotApplied>, ProtocolError> {
        let root_device = EntryStat::of_directory(self.root)
            .map_err(|error| crate::filesystem::io_error(error, &self.record.path))?
            .dev;
        let wanted: HashSet<ContentDigest> = changes
            .iter()
            .filter_map(|change| Content::from_wire(change.target.as_ref()?)?.digest())
            .collect();
        let mut sources = HashMap::new();
        if !wanted.is_empty() {
            self.index
                .each_seen(|path, content| {
                    if let Some(digest) = content.digest()
                        && wanted.contains(&digest)
                        && !self.held.contains(path)
                        && !self.uncopyable.contains(&digest)
                    {
                        sources.entry(digest).or_insert_with(|| path.to_owned());
                    }
                })
                .map_err(storage_error)?;
        }
        let common = self.index.common_count().map_err(storage_error)?;
        let mut run = Run {
            opener: Opener::new(self.root),
            root_device,
            common,
            rows: BTreeMap::new(),
            within: None,
            pending: Vec::new(),
            pending_bytes: 0,
            places: BTreeSet::new(),
            copied: HashSet::new(),
            directories: BTreeSet::new(),
            adopted: Vec::new(),
            names: Names::default(),
            sources,
            not_applied: Vec::new(),
            folder: self,
        };
        for (index, change) in changes.iter().enumerate() {
            let path = change.path.as_str();
            if run.touches_pending(path) {
                run.flush()?;
            }
            if let Err(failure) = run.change(index, path, change) {
                run.note(index, failure)?;
            }
            if run.pending.len() >= BATCH_FILES
                || run.pending_bytes >= BATCH_BYTES
                || run.rows.len() >= 4 * BATCH_FILES
            {
                run.flush()?;
            }
        }
        run.flush()?;
        run.not_applied.sort_by_key(|entry| entry.index);
        Ok(run.not_applied)
    }
}

impl Run<'_, '_> {
    fn note(&mut self, change: usize, failure: Failure) -> Result<(), ProtocolError> {
        match failure {
            Failure::Fatal(error) => Err(error),
            Failure::Refusal(Refusal { reason, message }) => {
                self.not_applied.push(NotApplied {
                    index: change as u32,
                    reason,
                    message,
                });
                Ok(())
            }
        }
    }

    fn row(&self, path: &str) -> Result<Row, Failure> {
        match self.rows.get(path) {
            Some(row) => Ok(*row),
            None => Ok(self.folder.index.row(path)?),
        }
    }

    fn put(&mut self, path: &str, row: Row) -> Result<(), Failure> {
        let had = self.row(path)?.common.is_some();
        match (had, row.common.is_some()) {
            (false, true) => {
                if self.common >= self.folder.record.limits.max_entries {
                    return Err(Refusal::refused("the folder has its most entries"));
                }
                self.common += 1;
            }
            (true, false) => self.common -= 1,
            _ => {}
        }
        if row.common != Some(Content::Directory) {
            self.within = None;
        }
        self.rows.insert(path.to_owned(), row);
        if row.common.is_some() {
            self.put_around(split(path).0)?;
        }
        Ok(())
    }

    /// The common state is a tree: what is around an entry of it is a directory
    /// of it, whatever is on the disk.
    fn put_around(&mut self, directory: &str) -> Result<(), Failure> {
        if directory.is_empty() || self.within.as_deref() == Some(directory) {
            return Ok(());
        }
        let row = self.row(directory)?;
        if row.common != Some(Content::Directory) {
            let mark = if row.mark.not_storable() {
                row.mark
            } else {
                self.not_storable(directory, &row)?.unwrap_or_default()
            };
            self.put(
                directory,
                Row {
                    common: Some(Content::Directory),
                    mark,
                    ..row
                },
            )?;
        }
        self.within = Some(directory.to_owned());
        Ok(())
    }

    /// The path as names are compared here.
    fn folded(&self, path: &str) -> String {
        if self.folder.ignores_case {
            path.to_lowercase()
        } else {
            path.to_owned()
        }
    }

    /// The change, or one around it, is at a place where a file waits.
    fn touches_pending(&self, path: &str) -> bool {
        if self.places.is_empty() {
            return false;
        }
        let path = self.folded(path);
        let below = format!("{path}/");
        let mut around = Some(path.as_str());
        while let Some(place) = around {
            if self.places.contains(place) {
                return true;
            }
            around = place.rsplit_once('/').map(|(parent, _)| parent);
        }
        self.places
            .range(below.clone()..)
            .next()
            .is_some_and(|place| place.starts_with(&below))
    }

    fn change(&mut self, index: usize, path: &str, change: &FolderChange) -> Result<(), Failure> {
        let target = change
            .target
            .as_ref()
            .map(|target| Content::from_wire(target).expect("files were checked to have a digest"));
        let row = self.row(path)?;
        let expected = match &change.expected {
            ExpectedEntry::Common {} => row.common,
            ExpectedEntry::Absent {} => None,
            ExpectedEntry::Entry { content } => Content::from_wire(content),
        };
        if expected == target && !matches!(change.expected, ExpectedEntry::Common {}) {
            // Both sides had this. What is there now is the next change.
            let mark = Mark::None;
            self.adopt(path, target);
            return self.put(
                path,
                Row {
                    common: target,
                    mark,
                    ..row
                },
            );
        }
        if let Some(content) = target {
            self.correct_spelling(path, content)?;
            if let Some(mark) = self.not_storable(path, &row)? {
                return self.refuse_name(path, target, mark);
            }
        }
        self.check_way(path, target.is_some())?;
        let sizes = [expected, target, row.common];
        let current = self.look(path, &row, &sizes)?;
        if !current.other && current.content == target {
            self.adopt(path, target);
            return self.put(
                path,
                Row {
                    common: target,
                    seen: current.seen,
                    mark: Mark::None,
                },
            );
        }
        if current.other || current.content != expected {
            let is_unreported = row.common.is_none() || self.folder.held.contains(path);
            if is_unreported && current.stat.is_some() {
                self.want(path, row)?;
            }
            return Err(Refusal::changed(format!("{path} is not what was expected")));
        }
        match (current.content, target) {
            (Some(Content::Directory), None) => self.remove_directory(path),
            (Some(Content::File { .. }), None) => {
                self.remove_file(path, &current)?;
                self.put(path, Row::default())
            }
            (None, None) => unreachable!("nothing is there already"),
            (_, Some(Content::Directory)) => {
                if current.stat.is_some() {
                    self.remove_file(path, &current)?;
                }
                self.make_directory(path)
            }
            (from, Some(target)) => {
                if let (
                    Some(Content::File { digest, .. }),
                    Content::File {
                        digest: wanted,
                        executable,
                        ..
                    },
                ) = (from, target)
                    && digest == wanted
                {
                    return self.set_executable(path, target, executable, &current);
                }
                if from == Some(Content::Directory) {
                    self.check_empty(path)?;
                }
                self.stage(index, path, target, current.stat)
            }
        }
    }

    /// The entry becomes common as the machine has it, so that has to be on the
    /// disk before. If it was gone after a loss of power, it would look as if
    /// somebody had emptied or removed it, and the workspace would follow.
    fn adopt(&mut self, path: &str, target: Option<Content>) {
        self.directories.insert(split(path).0.to_owned());
        if target.is_some_and(Content::is_file) {
            self.adopted.push(path.to_owned());
        }
    }

    /// Whether this system cannot have an entry with this name here.
    fn not_storable(&mut self, path: &str, row: &Row) -> Result<Option<Mark>, Failure> {
        let mut around = split(path).0;
        while !around.is_empty() {
            if self.row(around)?.mark.not_storable() {
                return Ok(Some(Mark::NameTaken));
            }
            around = split(around).0;
        }
        let supported =
            |name: &str| name.len() <= MAX_NAME_BYTES && utf8_name(name.as_ref()).is_some();
        if !path.split('/').all(supported) {
            return Ok(Some(Mark::NameUnsupported));
        }
        let known = row.common.is_some() && !row.mark.not_storable();
        Ok((!known && self.has_alias(path)).then_some(Mark::NameTaken))
    }

    /// The entry on the way to `path`, or that one itself, that only has another
    /// spelling here.
    fn alias(&mut self, path: &str) -> Option<Alias> {
        if !self.folder.ignores_case {
            return None;
        }
        self.names.alias(&mut self.opener, path).ok().flatten()
    }

    fn has_alias(&mut self, path: &str) -> bool {
        self.alias(path).is_some()
    }

    /// Gives what is on the way to `path` the spelling that the workspace has, if
    /// nobody needs the other one. That is a directory that stayed because of
    /// something that only this machine has, or an entry that was renamed here in
    /// a folder whose changes do not count.
    fn correct_spelling(&mut self, path: &str, target: Content) -> Result<(), Failure> {
        let mut corrected = None;
        while let Some(alias) = self.alias(path) {
            if corrected.as_ref() == Some(&alias) || !self.may_correct(&alias, path, target)? {
                break;
            }
            let (parent, name) = split(&alias.path);
            let stored = split(&alias.stored).1;
            self.opener.forget();
            let refused = |error| Refusal::refused(format!("{}: {error}", alias.path));
            let directory = self.opener.directory(parent).map_err(refused)?;
            directory
                .rename(
                    stored.as_ref(),
                    directory,
                    name.as_ref(),
                    RenameMode::Replace,
                )
                .map_err(refused)?;
            self.directories.insert(parent.to_owned());
            self.names.remove(&alias.stored);
            self.names.add(&alias.path);
            corrected = Some(alias);
        }
        Ok(())
    }

    fn may_correct(&mut self, alias: &Alias, path: &str, target: Content) -> Result<bool, Failure> {
        let row = self.row(&alias.path)?;
        let is_directory = alias.path != path || target == Content::Directory;
        let was_here = row.common.is_some() && !row.mark.not_storable();
        if was_here && self.folder.record.access == FolderAccess::Edit {
            // Somebody has just renamed it, which is a change like any other.
            return Ok(false);
        }
        let Ok(stat) = self.opener.stat(&alias.path) else {
            return Ok(false);
        };
        let fits = if is_directory {
            stat.is_dir()
        } else {
            // One that was never this file is somebody else's.
            stat.is_file() && was_here
        };
        Ok(fits && self.row(&alias.stored)?.is_empty() && !self.has_below(&alias.stored, false)?)
    }

    fn refuse_name(
        &mut self,
        path: &str,
        target: Option<Content>,
        mark: Mark,
    ) -> Result<(), Failure> {
        // What is around it can be fine, and would look as if it was removed.
        let around = split(path).0;
        if !around.is_empty() {
            let row = self.row(around)?;
            if self.not_storable(around, &row)?.is_none()
                && let Err(failure) = self.make_directory(around)
                && !self.row(around)?.mark.not_storable()
            {
                return Err(failure);
            }
        }
        self.put(
            path,
            Row {
                common: target,
                seen: None,
                mark,
            },
        )?;
        let why = match mark {
            Mark::NameTaken => "an entry whose name differs only in its spelling is there",
            _ => "this system has no such names",
        };
        Err(Refusal::because(
            NotAppliedReason::NotStorable,
            format!("{path}: {why}"),
        ))
    }

    /// Looks for anything but a directory on the way to `path`.
    fn check_way(&mut self, path: &str, creates: bool) -> Result<(), Failure> {
        let parent = split(path).0;
        let error = match self.opener.directory(parent) {
            Ok(_) => return Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => error,
        };
        if !is_not_directory(&error) {
            return Err(Refusal::refused(format!("{parent}: {error}")));
        }
        let mut around = String::new();
        for name in parent.split('/') {
            around = join(&around, name);
            let Ok(stat) = self.opener.stat(&around) else {
                break;
            };
            match stat.kind {
                FileKind::Directory => {}
                FileKind::File => {
                    if !creates {
                        return Ok(());
                    }
                    let row = self.row(&around)?;
                    if row.common.is_none() {
                        self.want(&around, row)?;
                    }
                    return Err(Refusal::changed(format!("{around} is a file")));
                }
                FileKind::Symlink | FileKind::Other => {
                    return if self.replaces_links() {
                        Ok(())
                    } else {
                        Err(Refusal::refused(format!("{around} is a link or device")))
                    };
                }
            }
        }
        Err(Refusal::changed(format!("{parent} was replaced")))
    }

    /// A folder that takes nothing from the machine has no use for its links.
    fn replaces_links(&self) -> bool {
        self.folder.record.access == FolderAccess::Read
    }

    /// Scans report the entry from now on, whatever patterns and limits say.
    fn want(&mut self, path: &str, row: Row) -> Result<(), Failure> {
        self.put(
            path,
            Row {
                mark: Mark::Wanted,
                ..row
            },
        )
    }

    /// What is at `path`. A file is only read if its size is one of `sizes`.
    fn look(
        &mut self,
        path: &str,
        row: &Row,
        sizes: &[Option<Content>],
    ) -> Result<Current, Failure> {
        let nothing = |stat| Current {
            content: None,
            stat,
            seen: None,
            other: false,
        };
        let stat = match self.opener.stat(path) {
            Ok(stat) => stat,
            Err(error) if error.kind() == io::ErrorKind::NotFound || is_not_directory(&error) => {
                return Ok(nothing(None));
            }
            Err(error) => return Err(Refusal::refused(format!("{path}: {error}"))),
        };
        if self.has_alias(path) {
            return Ok(nothing(None));
        }
        let entry = |content, seen| Current {
            content: Some(content),
            stat: Some(stat),
            seen: Some(seen),
            other: false,
        };
        match stat.kind {
            FileKind::Symlink | FileKind::Other if self.replaces_links() => Ok(nothing(Some(stat))),
            FileKind::Symlink | FileKind::Other => {
                Err(Refusal::refused(format!("{path} is a link or device")))
            }
            FileKind::Directory => {
                let content = Content::Directory;
                Ok(entry(
                    content,
                    Seen {
                        content,
                        stamp: None,
                        settled: true,
                    },
                ))
            }
            FileKind::File => {
                let fits = |content: &Option<Content>| matches!(content, Some(Content::File { size, .. }) if *size == stat.size);
                if !sizes.iter().any(fits) {
                    if let Err(error) = self.opener.open(path) {
                        // Scans do not report it either.
                        return Err(Refusal::refused(format!("{path}: {error}")));
                    }
                    return Ok(Current {
                        other: true,
                        ..nothing(Some(stat))
                    });
                }
                if let Some(seen) = row.seen
                    && seen.settled
                    && seen.stamp == Some(Stamp::of(&stat))
                {
                    return Ok(entry(seen.content, seen));
                }
                match self.opener.read_settled(path, &mut vec![0; 64 * 1024]) {
                    Found::File {
                        stat: read,
                        digest,
                        settled,
                    } if read.unchanged(&stat) => {
                        let content = Content::File {
                            size: stat.size,
                            executable: executable(self.folder.record, row.common, &stat),
                            digest,
                        };
                        Ok(entry(
                            content,
                            Seen {
                                content,
                                stamp: Some(Stamp::of(&stat)),
                                settled,
                            },
                        ))
                    }
                    Found::Unreadable => Err(Refusal::refused(format!("{path} cannot be read"))),
                    _ => Err(Refusal::changed(format!("{path} is being changed"))),
                }
            }
        }
    }

    /// Removes a file or link that [`Self::look`] found.
    fn remove_file(&mut self, path: &str, current: &Current) -> Result<(), Failure> {
        if self.copied.contains(path) {
            self.flush()?;
        }
        if let Some(digest) = current.content.and_then(Content::digest) {
            self.keep_claimed(path, &digest)?;
        }
        let (parent, name) = split(path);
        let refused = |error| Refusal::refused(format!("{path}: {error}"));
        let directory = self.opener.directory(parent).map_err(refused)?;
        let now = directory.stat(name.as_ref()).map_err(refused)?;
        if !current.stat.is_some_and(|stat| stat.unchanged(&now)) {
            return Err(Refusal::changed(format!("{path} is being changed")));
        }
        directory.unlink(name.as_ref()).map_err(refused)?;
        self.directories.insert(parent.to_owned());
        self.names.remove(path);
        (self.folder.step)(Step::Removed)?;
        Ok(())
    }

    /// The runtime counts on a content that is only in this file.
    fn keep_claimed(&mut self, path: &str, digest: &ContentDigest) -> Result<(), Failure> {
        if !self.folder.claimed.contains(digest) {
            return Ok(());
        }
        if let Ok(file) = self.opener.open(path) {
            self.folder.received.keep(self.folder.index, digest, file)?;
        }
        Ok(())
    }

    fn has_common_below(&self, path: &str) -> Result<bool, Failure> {
        self.has_below(path, true)
    }

    /// Whether there is a row below `path`, and with `common` one with a common
    /// state.
    fn has_below(&self, path: &str, common: bool) -> Result<bool, Failure> {
        let first = format!("{path}/");
        let new = self
            .rows
            .range(first.clone()..)
            .take_while(|(below, _)| below.starts_with(&first))
            .any(|(_, row)| row.common.is_some() || (!common && !row.is_empty()));
        let stored = |below: &str| !self.rows.contains_key(below);
        Ok(new || self.folder.index.has_below(path, common, stored)?)
    }

    fn remove_directory(&mut self, path: &str) -> Result<(), Failure> {
        if self.has_common_below(path)? {
            return Err(Refusal::changed(format!(
                "{path} holds entries of the common state"
            )));
        }
        let (parent, name) = split(path);
        self.opener.forget();
        let refused = |error| Refusal::refused(format!("{path}: {error}"));
        let directory = self.opener.directory(parent).map_err(refused)?;
        match directory.rmdir(name.as_ref()) {
            Ok(()) => {
                self.directories.insert(parent.to_owned());
                self.names.remove(path);
                (self.folder.step)(Step::Removed)?;
            }
            Err(error) if is_not_empty(&error) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(refused(error)),
        }
        self.put(path, Row::default())
    }

    fn check_empty(&mut self, path: &str) -> Result<(), Failure> {
        if self.has_common_below(path)? {
            return Err(Refusal::changed(format!(
                "{path} holds entries of the common state"
            )));
        }
        match self
            .opener
            .directory(path)
            .and_then(|directory| directory.names())
        {
            Ok(names) if names.is_empty() => Ok(()),
            Ok(_) if self.folder.index.has_seen_below(path)? => {
                Err(Refusal::changed(format!("{path} holds new entries")))
            }
            // Nothing of the machine's own is destroyed for it.
            Ok(_) => Err(Refusal::refused(format!(
                "{path} holds entries that stay on the machine"
            ))),
            Err(error) => Err(Refusal::refused(format!("{path}: {error}"))),
        }
    }

    /// Makes the directory and those around it.
    fn make_directory(&mut self, path: &str) -> Result<(), Failure> {
        if path.is_empty() {
            return Ok(());
        }
        if self.has_alias(path) {
            return self.refuse_name(path, Some(Content::Directory), Mark::NameTaken);
        }
        match self.opener.directory(path) {
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound || is_not_directory(&error) => {
                let (parent, name) = split(path);
                self.make_directory(parent)?;
                let refused = |error: io::Error| Refusal::refused(format!("{path}: {error}"));
                let replaces_links = self.replaces_links();
                let directory = self.opener.directory(parent).map_err(refused)?;
                if replaces_links
                    && let Ok(stat) = directory.stat(name.as_ref())
                    && matches!(stat.kind, FileKind::Symlink | FileKind::Other)
                {
                    directory.unlink(name.as_ref()).map_err(refused)?;
                }
                match directory.mkdir(name.as_ref(), DEFAULT_DIRECTORY_MODE) {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                        return Err(Refusal::changed(format!("{path} was made meanwhile")));
                    }
                    Err(error) if is_bad_name(&error) => {
                        return self.refuse_name(
                            path,
                            Some(Content::Directory),
                            Mark::NameUnsupported,
                        );
                    }
                    Err(error) => return Err(refused(error)),
                }
                self.directories.insert(parent.to_owned());
                self.names.add(path);
                (self.folder.step)(Step::MadeDirectory)?;
            }
            Err(error) => return Err(Refusal::refused(format!("{path}: {error}"))),
        }
        let row = self.row(path)?;
        let content = Content::Directory;
        let made = Row {
            common: Some(content),
            seen: Some(Seen {
                content,
                stamp: None,
                settled: true,
            }),
            mark: Mark::None,
        };
        if row == made {
            Ok(())
        } else {
            self.put(path, made)
        }
    }

    /// The content is right, only the mode is not.
    fn set_executable(
        &mut self,
        path: &str,
        target: Content,
        executable: bool,
        current: &Current,
    ) -> Result<(), Failure> {
        let mut stat = current.stat.expect("a file that is there");
        let mut settled = current.seen.is_some_and(|seen| seen.settled);
        if !cfg!(windows) && !self.folder.record.no_executables {
            let refused = |error: io::Error| Refusal::refused(format!("{path}: {error}"));
            let file = self.opener.open(path).map_err(refused)?;
            set_mode(&file, mode(Some(&stat), executable))
                .and_then(|()| flush_file(&file))
                .map_err(refused)?;
            stat = EntryStat::of_file(&file).map_err(refused)?;
            settled = false;
            self.folder.record.no_executables |= stat.executable() != executable;
        }
        self.put_file(path, target, &stat, settled)
    }

    /// The file at `path` is `target` now, on both sides.
    fn put_file(
        &mut self,
        path: &str,
        target: Content,
        stat: &EntryStat,
        settled: bool,
    ) -> Result<(), Failure> {
        self.put(
            path,
            Row {
                common: Some(target),
                seen: Some(Seen {
                    content: target,
                    stamp: Some(Stamp::of(stat)),
                    settled,
                }),
                mark: Mark::None,
            },
        )
    }

    /// Has the content written with those of the next files.
    fn stage(
        &mut self,
        change: usize,
        path: &str,
        target: Content,
        replaces: Option<EntryStat>,
    ) -> Result<(), Failure> {
        let Content::File { size, digest, .. } = target else {
            unreachable!("directories are not staged")
        };
        if self.row(path)?.common.is_none()
            && self.common as usize + self.pending.len()
                >= self.folder.record.limits.max_entries as usize
        {
            return Err(Refusal::refused("the folder has its most entries"));
        }
        let source = match self.folder.received.find(self.folder.index, &digest)? {
            Some(content) => Source::Received(content),
            None if size == 0 => Source::Nothing,
            None => match self.sources.get(&digest) {
                Some(from) => Source::Folder(from.clone()),
                None => return Err(missing_content(path)),
            },
        };
        if let Some(replaced) = self.row(path)?.current().and_then(Content::digest) {
            self.keep_claimed(path, &replaced)?;
        }
        let parent = split(path).0;
        if let Err(failure) = self.make_directory(parent) {
            return match self.row(parent)?.mark {
                mark if mark.not_storable() => {
                    self.refuse_name(path, Some(target), Mark::NameTaken)
                }
                _ => Err(failure),
            };
        }
        self.places.insert(self.folded(path));
        if let Source::Folder(from) = &source {
            self.copied.insert(from.clone());
        }
        self.pending_bytes += size;
        self.pending.push(Pending {
            change,
            path: path.to_owned(),
            staged: stage_name(),
            target,
            replaces,
            source,
            written: None,
        });
        Ok(())
    }

    /// Writes the contents of `pending` next to their places. Answers those
    /// that are there now.
    fn write_pending(&mut self, pending: Vec<Pending>) -> Result<Vec<Pending>, ProtocolError> {
        let (root, root_device) = (self.folder.root, self.root_device);
        let start = || StageWriter {
            root_device,
            targets: Opener::new(root),
            sources: Opener::new(root),
            received: None,
            buffer: vec![0; 64 * 1024],
        };
        let written = on_threads(&pending, start, |writer, file| writer.write(file));
        let mut staged = Vec::with_capacity(pending.len());
        for (mut file, written) in pending.into_iter().zip(written) {
            let failure = match written {
                Ok(stat) => {
                    file.written = Some(stat);
                    staged.push(file);
                    continue;
                }
                Err(failure) => failure,
            };
            if let Failure::Refusal(refusal) = &failure
                && refusal.reason == NotAppliedReason::MissingContent
                && let Some(digest) = file.target.digest()
            {
                if matches!(file.source, Source::Folder(_)) {
                    // It is not what the last comparison found.
                    self.folder.uncopyable.insert(digest);
                } else {
                    // It is damaged, or it would have been found.
                    self.folder
                        .index
                        .write(|writer| writer.forget_received(&digest))
                        .map_err(storage_error)?;
                }
            }
            self.note(file.change, failure)?;
        }
        Ok(staged)
    }

    /// Renames what waits, and stores the new rows.
    fn flush(&mut self) -> Result<(), ProtocolError> {
        let pending = std::mem::take(&mut self.pending);
        self.pending_bytes = 0;
        self.places.clear();
        self.copied.clear();
        self.opener.forget();
        self.names.forget();
        if pending.is_empty() && self.rows.is_empty() {
            return Ok(());
        }
        let mut discarded = Vec::new();
        let pending = if pending.is_empty() {
            pending
        } else {
            self.write_pending(pending)?
        };
        if !pending.is_empty() {
            (self.folder.step)(Step::Staged)?;
            self.flush_files(&pending)?;
            self.folder
                .index
                .write(|writer| {
                    for file in &pending {
                        writer.intent(&Intent {
                            path: file.path.clone(),
                            staged: file.staged.clone(),
                            target: file.target,
                        })?;
                    }
                    Ok(())
                })
                .map_err(storage_error)?;
            (self.folder.step)(Step::Noted)?;
            discarded = self.place_pending(pending)?;
        }
        self.opener.forget();
        self.names.forget();
        self.flush_places()?;
        (self.folder.step)(Step::AllRenamed)?;
        let rows = std::mem::take(&mut self.rows);
        let record = &*self.folder.record;
        self.folder
            .index
            .write(|writer| {
                for (path, row) in &rows {
                    writer.row(path, row)?;
                }
                writer.clear_intents()?;
                writer.record(record)
            })
            .map_err(storage_error)?;
        (self.folder.step)(Step::Stored)?;
        // Not earlier: a note without its file means that it was renamed.
        for file in discarded {
            let parent = split(&file.path).0;
            if let Ok(directory) = self.opener.directory(parent) {
                let _ = directory.unlink(file.staged.as_ref());
            }
        }
        self.opener.forget();
        Ok(())
    }

    /// Renames staged files to their places. Answers those that are still
    /// staged.
    fn place_pending(&mut self, pending: Vec<Pending>) -> Result<Vec<Pending>, ProtocolError> {
        let (root, step) = (self.folder.root, self.folder.step);
        let stopped = AtomicBool::new(false);
        let placed = on_threads(
            &pending,
            || Opener::new(root),
            |opener, file| {
                if stopped.load(Ordering::Relaxed) {
                    return Err(Unplaced::NotTried);
                }
                let placed = place(opener, file);
                if let Err(error) = step(Step::Renamed) {
                    stopped.store(true, Ordering::Relaxed);
                    return Err(Unplaced::Failure(error.into()));
                }
                placed
            },
        );
        let mut discarded = Vec::new();
        for (file, placed) in pending.into_iter().zip(placed) {
            let placed = match placed {
                Ok(stat) => self.note_placed(&file, &stat),
                Err(Unplaced::Exists) => Err(self.taken_place(&file)?),
                Err(Unplaced::BadName) => {
                    self.refuse_name(&file.path, Some(file.target), Mark::NameUnsupported)
                }
                Err(Unplaced::Failure(failure)) => Err(failure),
                // Whatever stopped the others is an error of its own.
                Err(Unplaced::NotTried) => continue,
            };
            if let Err(failure) = placed {
                self.note(file.change, failure)?;
                discarded.push(file);
            }
        }
        Ok(discarded)
    }

    fn note_placed(&mut self, file: &Pending, stat: &EntryStat) -> Result<(), Failure> {
        self.directories.insert(split(&file.path).0.to_owned());
        if let (Source::Received(_), Some(digest)) = (&file.source, file.target.digest()) {
            self.folder.used.push(digest);
        }
        if !cfg!(windows)
            && let Content::File { executable, .. } = file.target
            && stat.executable() != executable
        {
            self.folder.record.no_executables = true;
        }
        let is_ours = file.written.is_some_and(|written| {
            (written.ino, written.size, written.modified) == (stat.ino, stat.size, stat.modified)
        });
        // Otherwise somebody may have written to it already, so it is read again.
        let settled = is_ours && shows_writes(stat);
        self.put_file(&file.path, file.target, stat, settled)
    }

    /// Something came to the place of a staged file in the meantime.
    fn taken_place(&mut self, file: &Pending) -> Result<Failure, ProtocolError> {
        let path = &file.path;
        let taken = (|| {
            if self.has_alias(path) {
                return self.refuse_name(path, Some(file.target), Mark::NameTaken);
            }
            let row = self.row(path)?;
            if row.common.is_none() {
                self.want(path, row)?;
            }
            Err(being_changed(path))
        })();
        Ok(taken.err().unwrap_or_else(|| being_changed(path)))
    }

    fn flush_filesystem(&self) -> Result<(), ProtocolError> {
        self.folder
            .root
            .flush_filesystem(stage_name().as_ref())
            .map_err(|error| crate::filesystem::io_error(error, &self.folder.record.path))
    }

    /// Waits until the staged files are on the disk.
    fn flush_files(&mut self, pending: &[Pending]) -> Result<(), ProtocolError> {
        let io = |error| crate::filesystem::io_error(error, &self.folder.record.path);
        if !Directory::FLUSHES_FILESYSTEM {
            // Each was flushed when it was written.
            return self.flush_filesystem();
        }
        if pending.len() > SINGLE_FLUSHES {
            return self.flush_filesystem();
        }
        for file in pending {
            let staged = join(split(&file.path).0, &file.staged);
            // If somebody removed it, the rename will find out.
            if let Ok(file) = self.opener.open(&staged) {
                flush_file(&file).map_err(io)?;
            }
        }
        Ok(())
    }

    /// Waits until everything is on the disk that the common state is about to
    /// say: renames, removals, and what comes from the machine as it is.
    fn flush_places(&mut self) -> Result<(), ProtocolError> {
        let adopted = std::mem::take(&mut self.adopted);
        let directories = std::mem::take(&mut self.directories);
        if adopted.is_empty() && directories.is_empty() {
            return Ok(());
        }
        let count = adopted.len() + directories.len();
        if Directory::FLUSHES_FILESYSTEM && count > SINGLE_FLUSHES {
            self.flush_filesystem()?;
            self.flush_elsewhere(&directories)?;
        } else {
            self.flush_adopted(&adopted)?;
            for path in directories.iter().filter(|_| cfg!(not(windows))) {
                // One that is gone again was removed after its entries.
                if let Ok(directory) = self.opener.directory(path) {
                    directory.sync().map_err(|error| self.disk_error(error))?;
                }
            }
            if !Directory::FLUSHES_FILESYSTEM {
                // Windows cannot flush a directory, but the journal that has its
                // changes.
                self.flush_filesystem()?;
            }
        }
        (self.folder.step)(Step::Flushed {
            files: adopted.len(),
            directories: directories.len(),
        })
    }

    fn disk_error(&self, error: io::Error) -> ProtocolError {
        crate::filesystem::io_error(error, &self.folder.record.path)
    }

    /// Directories of the folder can be on other filesystems.
    fn flush_elsewhere(&mut self, directories: &BTreeSet<String>) -> Result<(), ProtocolError> {
        let mut flushed = HashSet::from([self.root_device]);
        for path in directories {
            let Ok(directory) = self.opener.directory(path) else {
                continue;
            };
            let device = EntryStat::of_directory(directory).map(|stat| stat.dev);
            if device.is_ok_and(|device| flushed.insert(device)) {
                directory
                    .flush_filesystem(stage_name().as_ref())
                    .map_err(|error| self.disk_error(error))?;
            }
        }
        Ok(())
    }

    fn flush_adopted(&self, paths: &[String]) -> Result<(), ProtocolError> {
        let next = AtomicUsize::new(0);
        let failed = Mutex::new(None);
        let root = self.folder.root;
        let work = || {
            let mut opener = Opener::new(root);
            loop {
                let from = next.fetch_add(FLUSHES_PER_TURN, Ordering::Relaxed);
                let Some(turn) = paths.get(from..).filter(|turn| !turn.is_empty()) else {
                    return;
                };
                for path in turn.iter().take(FLUSHES_PER_TURN) {
                    let (parent, name) = split(path);
                    let file = opener
                        .directory(parent)
                        .and_then(|directory| directory.open_flush(name.as_ref()));
                    // One that is gone, or that a program holds, is the next
                    // change anyway.
                    if let Ok(file) = file
                        && let Err(error) = flush_file(&file)
                    {
                        *failed.lock().unwrap_or_else(|poison| poison.into_inner()) = Some(error);
                    }
                }
            }
        };
        let threads = std::thread::available_parallelism()
            .map_or(1, |count| count.get().min(MAX_WRITERS))
            .min(paths.len().div_ceil(FLUSHES_PER_TURN));
        std::thread::scope(|scope| {
            for _ in 1..threads {
                scope.spawn(work);
            }
            if threads > 0 {
                work();
            }
        });
        let failed = failed
            .into_inner()
            .unwrap_or_else(|poison| poison.into_inner());
        failed.map_or(Ok(()), |error| Err(self.disk_error(error)))
    }
}

/// Why a staged file is not at its place.
enum Unplaced {
    /// Something is there.
    Exists,
    BadName,
    Failure(Failure),
    NotTried,
}

/// Renames a staged file to its place, if nobody has changed that since.
fn place(opener: &mut Opener<'_>, file: &Pending) -> Result<EntryStat, Unplaced> {
    let (parent, name) = split(&file.path);
    let path = &file.path;
    let refused =
        |error: io::Error| Unplaced::Failure(Refusal::refused(format!("{path}: {error}")));
    let changed = || Unplaced::Failure(being_changed(path));
    let directory = opener.directory(parent).map_err(refused)?;
    let mut mode = RenameMode::NoReplace;
    if let Some(replaced) = &file.replaces {
        let now = match directory.stat(name.as_ref()) {
            Ok(now) => now,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Err(changed()),
            Err(error) => return Err(refused(error)),
        };
        match replaced.kind {
            FileKind::Directory => match directory.rmdir(name.as_ref()) {
                Ok(()) => {}
                Err(error) if is_not_empty(&error) => return Err(changed()),
                Err(error) => return Err(refused(error)),
            },
            _ if !now.unchanged(replaced) => return Err(changed()),
            _ => mode = RenameMode::Replace,
        }
    }
    let mut renamed = directory.rename(file.staged.as_ref(), directory, name.as_ref(), mode);
    if mode == RenameMode::NoReplace && renamed.as_ref().is_err_and(cannot_rename_exclusively) {
        if directory.stat(name.as_ref()).is_ok() {
            return Err(changed());
        }
        renamed = directory.rename(
            file.staged.as_ref(),
            directory,
            name.as_ref(),
            RenameMode::Replace,
        );
    }
    match renamed {
        Ok(()) => directory.stat(name.as_ref()).map_err(refused),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Err(Unplaced::Exists),
        Err(error) if is_bad_name(&error) => Err(Unplaced::BadName),
        Err(error) => Err(refused(error)),
    }
}

fn being_changed(path: &str) -> Failure {
    Refusal::changed(format!("{path} is being changed"))
}

/// Whatever somebody writes to this file from now on shows in its times, also
/// within the same moment. Only for a file that was written and then renamed by
/// us: writing sets the time of the last write to now, and that is after the
/// rename and not before it, as it is here. On a filesystem with coarse times
/// both can be the same.
fn shows_writes(stat: &EntryStat) -> bool {
    let is_fine = stat.modified.1 % 1_000_000 != 0 && stat.changed.1 % 1_000_000 != 0;
    is_fine && stat.modified < stat.changed
}

/// Does `work` for each file on several threads, and answers in their order. A
/// thread takes one directory after the other, or a part of it if it is large.
fn on_threads<S, T: Send>(
    pending: &[Pending],
    start: impl Fn() -> S + Sync,
    work: impl Fn(&mut S, &Pending) -> T + Sync,
) -> Vec<T> {
    let mut turns = Vec::new();
    let (mut begins, mut bytes) = (0, 0);
    for (index, file) in pending.iter().enumerate() {
        let is_elsewhere = split(&file.path).0 != split(&pending[begins].path).0;
        if index > begins && (is_elsewhere || bytes >= TURN_BYTES) {
            turns.push(begins..index);
            (begins, bytes) = (index, 0);
        }
        if let Content::File { size, .. } = file.target {
            bytes += size;
        }
    }
    turns.push(begins..pending.len());

    let next = AtomicUsize::new(0);
    let results = Mutex::new(Vec::with_capacity(turns.len()));
    let run = || {
        let mut state = start();
        while let Some(turn) = turns.get(next.fetch_add(1, Ordering::Relaxed)) {
            let done: Vec<T> = pending[turn.clone()]
                .iter()
                .map(|file| work(&mut state, file))
                .collect();
            results
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .push((turn.start, done));
        }
    };
    let threads = std::thread::available_parallelism()
        .map_or(1, |count| count.get().min(MAX_WRITERS))
        .min(turns.len());
    std::thread::scope(|scope| {
        for _ in 1..threads {
            scope.spawn(run);
        }
        run();
    });
    let mut results = results
        .into_inner()
        .unwrap_or_else(|poison| poison.into_inner());
    results.sort_unstable_by_key(|(begins, _)| *begins);
    results.into_iter().flat_map(|(_, done)| done).collect()
}

/// Whether names that differ only in upper and lower case are one here. That
/// depends on the filesystem, so it is tried out.
pub(super) fn ignores_case(root: &Directory) -> bool {
    let name = stage_name();
    let usual = cfg!(any(target_os = "macos", windows));
    if root.create_file(name.as_ref(), PRIVATE_FILE_MODE).is_err() {
        return usual;
    }
    let other = root.stat(name.to_uppercase().as_ref());
    let _ = root.unlink(name.as_ref());
    match other {
        Ok(_) => true,
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Err(_) => usual,
    }
}

fn is_there(opener: &mut Opener<'_>, intent: &Intent) -> bool {
    let Content::File { size, digest, .. } = intent.target else {
        return false;
    };
    let has_size = opener
        .stat(&intent.path)
        .is_ok_and(|stat| stat.is_file() && stat.size == size);
    has_size
        && matches!(
            opener.read_settled(&intent.path, &mut vec![0; 64 * 1024]),
            Found::File { digest: found, .. } if found == digest
        )
}

/// Finishes the notes of an interrupted apply. A file was renamed if its
/// temporary file is gone and the right content is at its place. The first
/// alone proves nothing: somebody can have removed the temporary file.
pub(super) fn recover(index: &mut Index, root: &Directory) -> Result<(), ProtocolError> {
    let intents = index.intents().map_err(storage_error)?;
    if intents.is_empty() {
        return Ok(());
    }
    let mut opener = Opener::new(root);
    let mut placed = Vec::new();
    let mut staged = Vec::new();
    for intent in intents {
        let name = join(split(&intent.path).0, &intent.staged);
        match opener.directory(split(&intent.path).0) {
            Ok(_) => {}
            // What happened to it is unknown: the common state stays.
            Err(error) if error.kind() == io::ErrorKind::NotFound || is_not_directory(&error) => {
                continue;
            }
            Err(error) => return Err(crate::filesystem::io_error(error, &intent.path)),
        }
        match opener.stat(&name) {
            Ok(_) => staged.push(name),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if is_there(&mut opener, &intent) {
                    placed.push(intent);
                }
            }
            Err(error) => return Err(crate::filesystem::io_error(error, &intent.path)),
        }
    }
    // The directories around them were made in the same step.
    let mut around = BTreeSet::new();
    for intent in &placed {
        let mut path = split(&intent.path).0;
        while !path.is_empty()
            && !around.contains(path)
            && index.row(path).map_err(storage_error)?.common != Some(Content::Directory)
        {
            around.insert(path.to_owned());
            path = split(path).0;
        }
    }
    let directory = Row {
        common: Some(Content::Directory),
        seen: Some(Seen {
            content: Content::Directory,
            stamp: None,
            settled: true,
        }),
        mark: Mark::None,
    };
    index
        .write(|writer| {
            for path in &around {
                writer.row(path, &directory)?;
            }
            for intent in &placed {
                writer.row(
                    &intent.path,
                    &Row {
                        common: Some(intent.target),
                        // Without a stamp it is read before anybody relies on it.
                        seen: Some(Seen {
                            content: intent.target,
                            stamp: None,
                            settled: false,
                        }),
                        mark: Mark::None,
                    },
                )?;
            }
            writer.clear_intents()
        })
        .map_err(storage_error)?;
    for name in staged {
        if let Ok(directory) = opener.directory(split(&name).0) {
            let _ = directory.unlink(split(&name).1.as_ref());
        }
    }
    Ok(())
}

/// Another name each time, which scans skip.
fn stage_name() -> String {
    format!("{STAGE_PREFIX}{:032x}", rand::random::<u128>())
}

fn missing_content(path: &str) -> Failure {
    Refusal::because(
        NotAppliedReason::MissingContent,
        format!("the content of {path} is missing"),
    )
}

/// Writes contents next to their places, on a thread of its own.
struct StageWriter<'a> {
    root_device: u64,
    targets: Opener<'a>,
    sources: Opener<'a>,
    /// The file with received contents that was read last.
    received: Option<OpenedContent>,
    buffer: Vec<u8>,
}

impl StageWriter<'_> {
    fn write(&mut self, pending: &Pending) -> Result<EntryStat, Failure> {
        let path = &pending.path;
        let Content::File {
            size,
            executable,
            digest,
        } = pending.target
        else {
            unreachable!("directories are not staged")
        };
        let source: Option<Box<dyn Read + '_>> = match &pending.source {
            Source::Nothing => Some(Box::new(io::empty())),
            Source::Received(content) => content
                .open_again(&mut self.received)
                .ok()
                .map(|file| Box::new(file) as Box<dyn Read>),
            // One byte more shows that it has grown.
            Source::Folder(from) => self
                .sources
                .open(from)
                .ok()
                .map(|file| Box::new(file.take(size + 1)) as Box<dyn Read>),
        };
        let mut source = source.ok_or_else(|| missing_content(path))?;
        #[cfg_attr(not(windows), allow(unused_variables))]
        let (parent, name) = split(path);
        let refused = |error: io::Error| Refusal::refused(format!("{path}: {error}"));
        let directory = self.targets.directory(parent).map_err(refused)?;
        let mut file = directory
            .create_file(pending.staged.as_ref(), PRIVATE_FILE_MODE)
            .map_err(refused)?;
        let replaced = pending.replaces.filter(EntryStat::is_file);
        let written = copy(&mut source, &mut file, &mut self.buffer).and_then(|copied| {
            if copied != (size, digest) {
                return Ok(None);
            }
            set_mode(&file, mode(replaced.as_ref(), executable))?;
            #[cfg(windows)]
            if replaced.is_some() {
                directory.permissions(name.as_ref())?.apply(&file)?;
            }
            let stat = EntryStat::of_file(&file)?;
            // Flushing the filesystem of the folder does not reach another one.
            if !Directory::FLUSHES_FILESYSTEM || stat.dev != self.root_device {
                flush_file(&file)?;
            }
            Ok(Some(stat))
        });
        drop(file);
        let failure = match written {
            Ok(Some(stat)) => return Ok(stat),
            Ok(None) => missing_content(path),
            Err(error) => refused(error),
        };
        let _ = directory.unlink(pending.staged.as_ref());
        Err(failure)
    }
}

fn copy(
    source: &mut dyn Read,
    file: &mut std::fs::File,
    buffer: &mut [u8],
) -> io::Result<(u64, ContentDigest)> {
    let mut hash = Sha256::new();
    let mut length = 0;
    loop {
        let count = match source.read(buffer) {
            Ok(0) => break,
            Ok(count) => count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        hash.update(&buffer[..count]);
        file.write_all(&buffer[..count])?;
        length += count as u64;
    }
    Ok((length, ContentDigest::from_sha256(hash.finalize().into())))
}

/// The mode of a file that takes the place of `replaced`.
fn mode(replaced: Option<&EntryStat>, executable: bool) -> u32 {
    let base = replaced.map_or(DEFAULT_FILE_MODE, |stat| stat.mode);
    if cfg!(windows) {
        base
    } else if executable {
        with_execute_bits(base)
    } else {
        base & !0o111
    }
}

fn is_not_empty(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::DirectoryNotEmpty | io::ErrorKind::AlreadyExists
    )
}

fn is_bad_name(error: &io::Error) -> bool {
    #[cfg(unix)]
    let bad_encoding = rustix::io::Errno::from_io_error(error) == Some(rustix::io::Errno::ILSEQ);
    #[cfg(not(unix))]
    let bad_encoding = false;
    bad_encoding || error.kind() == io::ErrorKind::InvalidFilename
}

/// The filesystem has no rename that refuses to replace.
fn cannot_rename_exclusively(error: &io::Error) -> bool {
    #[cfg(unix)]
    {
        matches!(
            rustix::io::Errno::from_io_error(error),
            Some(rustix::io::Errno::INVAL | rustix::io::Errno::NOSYS | rustix::io::Errno::NOTSUP)
        )
    }
    #[cfg(not(unix))]
    {
        let _ = error;
        false
    }
}
