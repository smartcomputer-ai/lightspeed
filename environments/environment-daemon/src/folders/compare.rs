//! One comparison: what is in the folder now against what the last one saw.
//!
//! It walks the folder, takes a file whose size, times and inode are the same
//! as it was, and reads the others on several threads. Nothing is written but
//! leftovers of the daemon's own temporary files are removed.
//!
//! An entry is only gone if its directory was listed without it. Whatever
//! goes wrong on the way to that holds the entry and everything below it: it
//! keeps what was known and is not reported.

use std::{
    cmp::Reverse,
    collections::HashSet,
    ffi::OsString,
    io,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use environment_protocol::{
    data::{
        folder::{FolderAccess, LeftBehindReason},
        fs::FileKind,
    },
    paths::{ContentDigest, TreePath},
};
use ignore::gitignore::Gitignore;

use super::{
    index::{Content, Mark, Record, Row, Seen, Stamp},
    rules::{Added, Rules, Verdict, is_generated},
    spelling::Names,
};
use crate::filesystem::{
    Confinement, Directory, EntryStat, ProtectedFiles, hash_file, is_not_directory, is_write_stage,
    utf8_name,
};

/// Prefix of a file that waits next to its target to be renamed.
pub(super) const STAGE_PREFIX: &str = ".lightspeed-folder-";
/// A file that changed this shortly before it was read may have changed again
/// since, without another size or time.
pub(super) const SETTLE: Duration = Duration::from_secs(2);
const BUFFER_BYTES: usize = 256 * 1024;
/// Files directly in a directory that are named one by one, for each reason.
const MAX_SINGLES: u32 = 100;
/// Ignored files that nobody is woken for. With more, some are heard.
const MAX_IGNORED: usize = 20_000;
/// Longer names cannot be stored everywhere.
pub(super) const MAX_NAME_BYTES: usize = 255;
/// From so many entries on, threads are worth it.
const LOOK_AHEAD_ROWS: usize = 500;

/// An entry during a comparison.
#[derive(Clone, Debug)]
pub(super) struct Entry {
    pub path: String,
    pub row: Row,
    /// Something keeps it from being compared. It counts as unchanged.
    pub held: bool,
    visited: bool,
    /// The row has to be stored.
    pub touched: bool,
}

impl Entry {
    /// An entry as an earlier comparison left it.
    pub fn stored(held: bool, path: String, row: Row) -> Self {
        Self {
            path,
            row,
            held,
            visited: true,
            touched: false,
        }
    }
}

/// Something that stays behind, without the count of its files.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Left {
    pub path: String,
    pub reason: LeftBehindReason,
    pub is_directory: bool,
    /// How many files, if that is known already.
    pub files: Option<u32>,
    /// Both sides have had it or something in it, and what it is now is not
    /// reported.
    pub unreported: bool,
}

impl Left {
    /// The same but for the number of files, which changes all the time.
    pub fn is_same(&self, other: &Self) -> bool {
        (&self.path, self.reason, self.unreported) == (&other.path, other.reason, other.unreported)
    }
}

pub(super) struct Comparison {
    /// In the byte order of the paths. Rows that say nothing any more are
    /// still in it, so that they are removed.
    pub entries: Vec<Entry>,
    /// Sorted by path.
    pub left: Vec<Left>,
    /// Files that a pattern leaves behind, also those that `left` only counts:
    /// such as logs that are written all the time.
    pub ignored: Vec<String>,
    /// Directories that were listed, without the folder itself.
    pub walked: Vec<String>,
    /// An entry is not as the last comparison saw it, besides those in `muted`.
    pub changed: bool,
    /// Entries that change too often in a folder that takes nothing from the
    /// machine. They are compared like all others, because a command relies on
    /// that, but nobody is woken for each change.
    pub muted: Vec<String>,
    /// A file is too new to be sure of it, or changed while it was read.
    pub unsettled: bool,
    /// How many new entries were remembered at the same time.
    #[cfg(test)]
    pub most_new: usize,
}

pub(super) struct Input<'a> {
    pub root: &'a Directory,
    pub record: &'a Record,
    pub patterns: &'a Gitignore,
    pub confinement: &'a Confinement,
    /// Files that are reported less often at the moment.
    pub too_often: &'a dyn Fn(&str) -> bool,
    /// Threads that read files.
    pub readers: usize,
}

pub(super) fn compare(input: &Input<'_>, rows: Vec<(String, Row)>) -> io::Result<Comparison> {
    let mut walk = Walk::new(input, rows);
    walk.run()?;
    walk.finish()
}

/// `path` below the directory `directory`, which is empty for the folder.
pub(super) fn join(directory: &str, name: &str) -> String {
    if directory.is_empty() {
        name.to_owned()
    } else {
        format!("{directory}/{name}")
    }
}

/// The path as others see it.
fn named(path: &str) -> String {
    if path.is_empty() {
        TreePath::ROOT.to_owned()
    } else {
        path.to_owned()
    }
}

/// There is nothing at the path.
pub(super) fn is_missing(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::NotFound || is_not_directory(error)
}

/// The directory of `path` and its name there.
pub(super) fn split(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap_or(("", path))
}

struct Frame {
    directory: Arc<Directory>,
    path: String,
    /// Left to visit, in reverse order.
    names: Vec<OsString>,
    added: Added,
    /// Only entries that both sides know: the directory itself stays behind,
    /// or the folder takes nothing from the machine.
    only_known: bool,
    let_through: bool,
    /// The directory or something in it is known.
    known: bool,
    /// The directory itself is known.
    has_row: bool,
    /// Counts the new files directly in it, once there are any.
    group: Option<usize>,
    /// It is empty, or something in it is reported.
    reported: bool,
    /// How many files directly in it stay behind, and why.
    singles: Vec<(LeftBehindReason, u32)>,
    /// Where they begin in `left`.
    left: usize,
}

/// New entries that are held back together.
struct Group {
    path: String,
    /// The whole directory is new, rather than some files in it.
    whole: bool,
    files: u32,
    directories: u32,
    bytes: u64,
    /// Where its entries begin in `new`, `left` and `walked`, and the depth of
    /// its frame.
    begins: usize,
    left: usize,
    walked: usize,
    depth: usize,
    exceeded: bool,
}

/// What an entry was found to be before the walk.
#[derive(Clone, Copy)]
enum Ahead {
    There(EntryStat),
    Missing,
    Unknown,
}

struct New {
    path: String,
    /// `None` for a directory.
    stat: Option<EntryStat>,
    group: Option<usize>,
    let_through: bool,
}

struct Walk<'a> {
    input: &'a Input<'a>,
    protected: ProtectedFiles,
    entries: Vec<Entry>,
    /// How many of them were there before, in the order of their paths.
    rows: usize,
    /// Places in `entries` of those that both sides know.
    known: Vec<u32>,
    rules: Rules<'a>,
    stack: Vec<Frame>,
    groups: Vec<Group>,
    new: Vec<New>,
    /// What the entries were found to be when the comparison began. Empty for a
    /// small folder.
    stats: Vec<Ahead>,
    /// Known files to read: their place in `entries` and what was found.
    reads: Vec<(usize, EntryStat)>,
    left: Vec<Left>,
    ignored: Vec<String>,
    walked: Vec<String>,
    changed: bool,
    muted: Vec<String>,
    unsettled: bool,
}

impl<'a> Walk<'a> {
    fn new(input: &'a Input<'a>, rows: Vec<(String, Row)>) -> Self {
        let entries: Vec<Entry> = rows
            .into_iter()
            .map(|(path, row)| Entry {
                path,
                row,
                held: false,
                visited: false,
                touched: false,
            })
            .collect();
        let known = entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| entry.row.is_known())
            .map(|(index, _)| index as u32)
            .collect();
        Self {
            protected: input.confinement.protected_files(),
            rows: entries.len(),
            entries,
            known,
            rules: Rules::new(input.patterns),
            stack: Vec::new(),
            groups: Vec::new(),
            new: Vec::new(),
            reads: Vec::new(),
            stats: Vec::new(),
            left: Vec::new(),
            ignored: Vec::new(),
            walked: Vec::new(),
            changed: false,
            muted: Vec::new(),
            unsettled: false,
            input,
        }
    }

    fn takes_changes(&self) -> bool {
        self.input.record.access == FolderAccess::Edit
    }

    fn find(&self, path: &str) -> Option<usize> {
        self.entries[..self.rows]
            .binary_search_by(|entry| entry.path.as_str().cmp(path))
            .ok()
    }

    /// The places of everything below `path`.
    fn below(&self, path: &str) -> std::ops::Range<usize> {
        let (first, last) = (format!("{path}/"), format!("{path}0"));
        let rows = &self.entries[..self.rows];
        let from = rows.partition_point(|entry| entry.path < first);
        let to = rows.partition_point(|entry| entry.path < last);
        from..to
    }

    fn knows_below(&self, path: &str) -> bool {
        let first = format!("{path}/");
        let from = self
            .known
            .partition_point(|index| self.entries[*index as usize].path < first);
        self.known
            .get(from)
            .is_some_and(|index| self.entries[*index as usize].path.starts_with(&first))
    }

    /// Leaves the entry and everything below it as it was. True if both sides
    /// have had something of it.
    fn hold(&mut self, path: &str) -> bool {
        let own = self.find(path);
        let mut is_common = false;
        for index in own.into_iter().chain(self.below(path)) {
            self.entries[index].held = true;
            self.entries[index].visited = true;
            is_common |= self.entries[index].row.common.is_some();
        }
        is_common
    }

    /// Notes something that only the machine has.
    fn leave_behind(&mut self, path: String, reason: LeftBehindReason, is_directory: bool) {
        let is_ignored = !is_directory && reason == LeftBehindReason::Ignored;
        if is_ignored && self.ignored.len() < MAX_IGNORED {
            self.ignored.push(path.clone());
        }
        if !is_directory && let Some(frame) = self.stack.last_mut() {
            let count = match frame.singles.iter_mut().find(|(known, _)| *known == reason) {
                Some((_, count)) => count,
                None => &mut frame.singles.push_mut((reason, 0)).1,
            };
            *count += 1;
            if *count > MAX_SINGLES {
                // The directory is named instead; see `leave`.
                return;
            }
        }
        self.left.push(Left {
            path,
            reason,
            is_directory,
            files: (!is_directory).then_some(1),
            unreported: false,
        });
    }

    /// Notes something that is held.
    fn leave_held(
        &mut self,
        path: String,
        reason: LeftBehindReason,
        is_directory: bool,
        is_common: bool,
    ) {
        self.left.push(Left {
            path,
            reason,
            is_directory,
            files: (!is_directory).then_some(1),
            unreported: is_common,
        });
    }

    /// Looks at every entry of the last comparison, on several threads: that
    /// is most of the work where nothing has changed, above all on Windows,
    /// which opens a file for it. Whether an entry is still there, only the
    /// walk tells.
    fn look_ahead(&mut self) {
        if self.rows < LOOK_AHEAD_ROWS {
            return;
        }
        let mut stats = vec![Ahead::Unknown; self.rows];
        let share = self.rows.div_ceil(self.input.readers.max(1));
        let root = self.input.root;
        std::thread::scope(|scope| {
            for (entries, stats) in self.entries.chunks(share).zip(stats.chunks_mut(share)) {
                scope.spawn(move || {
                    let mut opener = Opener::new(root);
                    for (entry, stat) in entries.iter().zip(stats) {
                        *stat = match opener.stat(&entry.path) {
                            Ok(stat) => Ahead::There(stat),
                            Err(error) if is_missing(&error) => Ahead::Missing,
                            Err(_) => Ahead::Unknown,
                        };
                    }
                });
            }
        });
        self.stats = stats;
    }

    fn run(&mut self) -> io::Result<()> {
        self.look_ahead();
        let directory = Arc::new(self.input.root.try_clone()?);
        // Without a list of the folder itself nothing is known at all.
        let names = sorted_names(&directory)?;
        let added = self.rules.enter(&directory, "", &names)?;
        self.stack.push(Frame {
            directory,
            path: String::new(),
            names,
            added,
            only_known: !self.takes_changes(),
            let_through: false,
            known: true,
            has_row: true,
            group: None,
            reported: true,
            singles: Vec::new(),
            left: 0,
        });
        while let Some(frame) = self.stack.last_mut() {
            match frame.names.pop() {
                Some(name) => self.visit(name),
                None => self.leave(),
            }
        }
        Ok(())
    }

    fn leave(&mut self) {
        let frame = self.stack.pop().expect("a frame to leave");
        self.rules.leave(frame.added);
        for (reason, count) in frame.singles {
            if count <= MAX_SINGLES {
                continue;
            }
            let mut index = 0;
            self.left.retain(|left| {
                index += 1;
                index <= frame.left
                    || left.is_directory
                    || left.unreported
                    || left.reason != reason
                    || split(&left.path).0 != frame.path
            });
            self.left.push(Left {
                path: named(&frame.path),
                reason,
                is_directory: true,
                files: Some(count),
                unreported: false,
            });
        }
        if !frame.has_row && !frame.only_known && (frame.known || frame.reported) {
            self.new.push(New {
                path: frame.path,
                stat: None,
                group: frame.group.filter(|_| !frame.known),
                let_through: frame.let_through,
            });
            if let Some(parent) = self.stack.last_mut() {
                parent.reported = true;
            }
        }
    }

    fn visit(&mut self, name: OsString) {
        let frame = self.stack.last().expect("a frame to visit");
        let directory = frame.directory.clone();
        let only_known = frame.only_known;
        let let_through = frame.let_through;
        let text = utf8_name(&name);
        if let Some(text) = text
            && is_stage(text)
        {
            if text.starts_with(STAGE_PREFIX) {
                // Nothing is being applied now, so nobody waits for it.
                let _ = directory.unlink(&name);
            }
            return;
        }
        let path = join(
            &frame.path,
            text.unwrap_or(&name.to_string_lossy().replace('/', "\u{fffd}")),
        );
        if text.is_none() || TreePath::new(path.as_str()).is_err() {
            if !only_known {
                self.leave_behind(path, LeftBehindReason::UnsupportedName, false);
            }
            return;
        }
        let row = self.find(&path);
        let has_row = row.is_some_and(|row| self.entries[row].row.is_known());
        let known = has_row || self.knows_below(&path);
        if only_known && !known {
            return;
        }
        if !known && text.is_some_and(|name| name.len() > MAX_NAME_BYTES) {
            // Windows and macOS count characters. Others could not store it.
            return self.leave_behind(path, LeftBehindReason::UnsupportedName, false);
        }
        let ahead = row.and_then(|row| match self.stats.get(row) {
            Some(Ahead::There(stat)) => Some(*stat),
            _ => None,
        });
        let stat = match ahead.map_or_else(|| directory.stat(&name), Ok) {
            Ok(stat) if !self.input.confinement.refuses(&self.protected, &stat) => stat,
            // Removed since the directory was listed.
            Err(error) if error.kind() == io::ErrorKind::NotFound => return,
            Ok(_) | Err(_) => return self.unreadable(path, false),
        };
        match stat.kind {
            FileKind::Symlink | FileKind::Other => {
                if !known {
                    let reason = match self.rules.judge(&path, false, let_through, false) {
                        Verdict::LeftBehind(reason) => reason,
                        _ => LeftBehindReason::NotAFile,
                    };
                    self.leave_behind(path, reason, false);
                } else if self.takes_changes() {
                    let is_common = self.hold(&path);
                    self.leave_held(path, LeftBehindReason::NotAFile, false, is_common);
                }
            }
            FileKind::File if has_row => self.known_file(row.expect("a known row"), stat),
            // The common state has a directory here. That is gone.
            FileKind::File if only_known => {}
            FileKind::File => self.new_file(path, stat),
            FileKind::Directory => self.directory(path, name, row.filter(|_| has_row), known),
        }
    }

    fn unreadable(&mut self, path: String, is_directory: bool) {
        let is_common = self.hold(&path);
        self.leave_held(path, LeftBehindReason::Unreadable, is_directory, is_common);
    }

    fn known_file(&mut self, index: usize, stat: EntryStat) {
        self.entries[index].visited = true;
        let entry = &self.entries[index];
        if self.unchanged(&entry.row, &stat) {
            return self.see(index, &stat, None);
        }
        let is_new_content = entry.row.seen.and_then(|seen| seen.stamp) != Some(Stamp::of(&stat));
        if is_new_content && entry.row.common.is_some() {
            // The runtime waits for one that is wanted, whatever it is.
            let reason = if !self.takes_changes() || entry.row.mark == Mark::Wanted {
                None
            } else if stat.size > self.input.record.limits.max_file_bytes {
                Some(LeftBehindReason::TooLarge)
            } else if (self.input.too_often)(&entry.path) {
                Some(LeftBehindReason::ChangesTooOften)
            } else {
                None
            };
            if let Some(reason) = reason {
                let path = entry.path.clone();
                self.entries[index].held = true;
                return self.leave_held(path, reason, false, true);
            }
        }
        self.reads.push((index, stat));
    }

    /// What was read before is still what is in the file.
    fn unchanged(&self, row: &Row, stat: &EntryStat) -> bool {
        row.seen
            .is_some_and(|seen| seen.settled && seen.stamp == Some(Stamp::of(stat)))
    }

    fn new_file(&mut self, path: String, stat: EntryStat) {
        let depth = self.stack.len();
        let frame = self.stack.last().expect("a frame around the file");
        let (group, inherited) = (frame.group, frame.let_through);
        let directory = frame.path.clone();
        let generated = is_generated(split(&path).1.as_ref(), None);
        let let_through = match self.rules.judge(&path, false, inherited, generated) {
            Verdict::LeftBehind(reason) => return self.leave_behind(path, reason, false),
            verdict => verdict == Verdict::LetThrough,
        };
        if !let_through && group.is_some_and(|group| self.groups[group].exceeded) {
            // It is held back with the others, however many there are.
            return;
        }
        if stat.size > self.input.record.limits.max_file_bytes {
            return self.leave_behind(path, LeftBehindReason::TooLarge, false);
        }
        if (self.input.too_often)(&path) {
            return self.leave_behind(path, LeftBehindReason::ChangesTooOften, false);
        }
        let group = group.unwrap_or_else(|| self.begin_group(directory, false, depth));
        let frame = self.stack.last_mut().expect("a frame around the file");
        frame.group = Some(group);
        frame.reported = true;
        self.new.push(New {
            path,
            stat: Some(stat),
            group: Some(group),
            let_through,
        });
        if !let_through {
            self.groups[group].files += 1;
            self.groups[group].bytes = self.groups[group].bytes.saturating_add(stat.size);
            self.check_group(group);
        }
    }

    fn begin_group(&mut self, path: String, whole: bool, depth: usize) -> usize {
        self.groups.push(Group {
            path,
            whole,
            files: 0,
            directories: 0,
            bytes: 0,
            begins: self.new.len(),
            left: self.left.len(),
            // Its own directory is the last one.
            walked: self.walked.len().saturating_sub(1),
            depth,
            exceeded: false,
        });
        self.groups.len() - 1
    }

    /// Stops at a directory with too many new files: how many more there are
    /// makes no difference.
    fn check_group(&mut self, index: usize) {
        let limits = &self.input.record.limits;
        let group = &mut self.groups[index];
        if group.exceeded
            || (group.files <= limits.max_new_files
                && group.directories <= limits.max_new_files
                && group.bytes <= limits.max_new_bytes)
        {
            return;
        }
        group.exceeded = true;
        if group.whole && !self.rules.may_let_through {
            self.new.truncate(group.begins);
            self.left.truncate(group.left);
            self.walked.truncate(group.walked);
            let depth = group.depth;
            while self.stack.len() >= depth {
                let frame = self.stack.pop().expect("the frame of the group");
                self.rules.leave(frame.added);
            }
        }
    }

    fn directory(&mut self, path: String, name: OsString, row: Option<usize>, known: bool) {
        let frame = self.stack.last().expect("a frame around the directory");
        let parent = frame.directory.clone();
        let (inherited, mut only_known) = (frame.let_through, frame.only_known);
        // What both sides know is below a group only if the group is not whole.
        let around = frame.group.filter(|group| self.groups[*group].whole);
        if !known
            && let Verdict::LeftBehind(reason) = self.rules.judge(&path, true, inherited, false)
        {
            return self.leave_behind(path, reason, true);
        }
        let opened = parent
            .child(&name)
            .and_then(|directory| Ok((sorted_names(&directory)?, directory)));
        let (names, directory) = match opened {
            Ok((names, directory)) => (names, Arc::new(directory)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return,
            Err(error) if is_not_directory(&error) => {
                // Replaced since its directory was listed: look again.
                self.unsettled = true;
                self.hold(&path);
                return;
            }
            Err(_) => return self.unreadable(path, true),
        };
        let mut let_through = inherited;
        if !only_known {
            let generated = is_generated(&name, Some(&names));
            match self.rules.judge(&path, true, inherited, generated) {
                Verdict::LeftBehind(reason) => {
                    self.leave_behind(path.clone(), reason, true);
                    if !known {
                        return;
                    }
                    only_known = true;
                }
                verdict => let_through = verdict == Verdict::LetThrough,
            }
        }
        let added = if only_known {
            Added::default()
        } else {
            match self.rules.enter(&directory, &path, &names) {
                Ok(added) => added,
                Err(_) => return self.unreadable(path, true),
            }
        };
        if let Some(index) = row {
            self.entries[index].visited = true;
            self.set_seen(
                index,
                Some(Seen {
                    content: Content::Directory,
                    stamp: None,
                    settled: true,
                }),
            );
        }
        self.walked.push(path.clone());
        let depth = self.stack.len() + 1;
        let group =
            (!known).then(|| around.unwrap_or_else(|| self.begin_group(path.clone(), true, depth)));
        self.stack.push(Frame {
            directory,
            path,
            reported: names.is_empty(),
            names,
            added,
            only_known,
            let_through,
            known,
            has_row: row.is_some(),
            group,
            singles: Vec::new(),
            left: self.left.len(),
        });
        if let Some(group) = group
            && !let_through
        {
            self.groups[group].directories += 1;
            self.check_group(group);
        }
    }

    fn set_seen(&mut self, index: usize, seen: Option<Seen>) {
        let entry = &mut self.entries[index];
        if entry.row.seen == seen {
            return;
        }
        if entry.row.current() != seen.map(|seen| seen.content) {
            let is_received = self.input.record.access == FolderAccess::Read;
            if is_received && (self.input.too_often)(&entry.path) {
                self.muted.push(entry.path.clone());
            } else {
                self.changed = true;
            }
        }
        entry.row.seen = seen;
        entry.touched = true;
    }

    /// Takes what a file is now: `read` if it was read, or else what it was.
    fn see(&mut self, index: usize, stat: &EntryStat, read: Option<(ContentDigest, bool)>) {
        let row = &self.entries[index].row;
        let (digest, settled) = read.unwrap_or_else(|| {
            let seen = row.seen.expect("a file that was seen before");
            (seen.content.digest().expect("a file"), seen.settled)
        });
        let seen = Seen {
            content: Content::File {
                size: stat.size,
                executable: executable(self.input.record, row.common, stat),
                digest,
            },
            stamp: Some(Stamp::of(stat)),
            settled,
        };
        self.unsettled |= !settled;
        self.set_seen(index, Some(seen));
    }

    fn finish(mut self) -> io::Result<Comparison> {
        #[cfg(test)]
        let most_new = self.new.len();
        self.hold_back_groups();
        // New entries go to the end for now, where `find` does not look.
        let new = std::mem::take(&mut self.new);
        for New { path, stat, .. } in new {
            let index = self.find(&path).unwrap_or_else(|| {
                self.entries.push(Entry {
                    path,
                    row: Row::default(),
                    held: false,
                    visited: false,
                    touched: false,
                });
                self.entries.len() - 1
            });
            self.entries[index].visited = true;
            match stat {
                None => self.set_seen(
                    index,
                    Some(Seen {
                        content: Content::Directory,
                        stamp: None,
                        settled: true,
                    }),
                ),
                Some(stat) if self.unchanged(&self.entries[index].row, &stat) => {
                    self.see(index, &stat, None);
                }
                Some(stat) => self.reads.push((index, stat)),
            }
        }
        self.read_files();
        self.settle_unvisited();
        self.entries
            .sort_unstable_by(|left, right| left.path.cmp(&right.path));
        self.left.sort_unstable();
        self.left.dedup();
        Ok(Comparison {
            entries: self.entries,
            left: self.left,
            ignored: self.ignored,
            walked: self.walked,
            changed: self.changed,
            muted: self.muted,
            unsettled: self.unsettled,
            #[cfg(test)]
            most_new,
        })
    }

    /// Applies the limits, and names what they hold back.
    fn hold_back_groups(&mut self) {
        let mut entries = vec![0usize; self.groups.len()];
        for group in self.new.iter().filter_map(|new| new.group) {
            entries[group] += 1;
        }
        let common = self
            .entries
            .iter()
            .filter(|entry| entry.row.common.is_some());
        let mut total = common.count() + self.new.len();
        for (group, count) in self.groups.iter().zip(&entries) {
            if group.exceeded {
                total -= count;
            }
        }
        // More than the folder may have in all: the largest groups wait.
        let mut order: Vec<usize> = (0..self.groups.len()).collect();
        order.sort_by_key(|group| Reverse(entries[*group]));
        for index in order {
            if total <= self.input.record.limits.max_entries as usize {
                break;
            }
            if !self.groups[index].exceeded {
                self.groups[index].exceeded = true;
                total -= entries[index];
            }
        }
        if self.groups.iter().all(|group| !group.exceeded) {
            return;
        }
        // Directories around something that is let through come with it.
        let mut around = HashSet::new();
        for new in self.new.iter().filter(|new| new.let_through) {
            let mut path = split(&new.path).0;
            while !path.is_empty() && around.insert(path.to_owned()) {
                path = split(path).0;
            }
        }
        let groups = &self.groups;
        self.new.retain(|new| {
            new.let_through
                || new.group.is_none_or(|group| !groups[group].exceeded)
                || (new.stat.is_none() && around.contains(&new.path))
        });
        for group in std::mem::take(&mut self.groups) {
            if group.exceeded {
                self.leave_behind(named(&group.path), LeftBehindReason::TooManyNew, true);
            }
        }
    }

    /// Reads files on several threads, and takes what they are.
    fn read_files(&mut self) {
        let mut reads = std::mem::take(&mut self.reads);
        // Neighbours share the directory that has to be opened.
        reads.sort_unstable_by(|left, right| {
            self.entries[left.0].path.cmp(&self.entries[right.0].path)
        });
        let next = AtomicUsize::new(0);
        let results = Mutex::new(Vec::with_capacity(reads.len()));
        let work = || {
            let mut opener = Opener::new(self.input.root);
            let mut buffer = vec![0; BUFFER_BYTES];
            loop {
                let from = next.fetch_add(READS_PER_TURN, Ordering::Relaxed);
                let Some(turn) = reads.get(from..) else { break };
                if turn.is_empty() {
                    break;
                }
                let done: Vec<_> = turn
                    .iter()
                    .take(READS_PER_TURN)
                    .map(|(index, _)| {
                        let path = &self.entries[*index].path;
                        (*index, opener.read_settled(path, &mut buffer))
                    })
                    .collect();
                lock(&results).extend(done);
            }
        };
        let readers = self.input.readers.min(reads.len().div_ceil(READS_PER_TURN));
        std::thread::scope(|scope| {
            for _ in 1..readers {
                scope.spawn(work);
            }
            if readers > 0 {
                work();
            }
        });
        let results = results
            .into_inner()
            .unwrap_or_else(|poison| poison.into_inner());
        for (index, found) in results {
            match found {
                Found::File {
                    stat,
                    digest,
                    settled,
                } => self.see(index, &stat, Some((digest, settled))),
                Found::Gone => self.set_seen(index, None),
                Found::Moving => {
                    self.unsettled = true;
                    self.entries[index].held = true;
                }
                Found::Unreadable => {
                    self.entries[index].held = true;
                    let Entry { path, row, .. } = &self.entries[index];
                    let (path, is_common) = (path.clone(), row.common.is_some());
                    self.leave_held(path, LeftBehindReason::Unreadable, false, is_common);
                }
            }
        }
    }

    /// Looks at a known entry that no directory listed. A listing can miss one
    /// that is renamed at the same time, and is no proof that it is gone.
    fn is_still_there(&mut self, index: usize, opener: &mut Opener<'_>, names: &mut Names) -> bool {
        let Entry { path, row, .. } = &self.entries[index];
        if !row.is_known()
            || row.seen.is_none()
            || matches!(self.stats.get(index), Some(Ahead::Missing))
            || self.is_gone(split(path).0)
        {
            return false;
        }
        let stat = match opener.stat(path) {
            Ok(stat) => stat,
            Err(error) if is_missing(&error) => return false,
            Err(_) => {
                let is_common = row.common.is_some();
                let path = path.clone();
                self.leave_held(path, LeftBehindReason::Unreadable, false, is_common);
                return true;
            }
        };
        if !self.takes_changes() && matches!(stat.kind, FileKind::Symlink | FileKind::Other) {
            // It counts as nothing here.
            return false;
        }
        // Where case makes no difference, it can be another entry.
        !matches!(names.alias(opener, path), Ok(Some(_)))
    }

    /// A known directory that this comparison did not find, once
    /// [`Self::settle_unvisited`] has been there.
    fn is_gone(&self, directory: &str) -> bool {
        self.find(directory).is_some_and(|index| {
            let Entry {
                row, visited, held, ..
            } = &self.entries[index];
            row.is_known() && !row.mark.not_storable() && !visited && !held && row.seen.is_none()
        })
    }

    /// Whether there is room now for an entry whose name was taken: nothing is
    /// there, or a directory that can get this name because nobody else needs it.
    /// Applying the change does that.
    fn has_room(&self, index: usize, opener: &mut Opener<'_>, names: &mut Names) -> bool {
        let Entry { path, row, .. } = &self.entries[index];
        if opener.is_free(path) {
            return true;
        }
        if row.common != Some(Content::Directory) {
            return false;
        }
        let Ok(Some(alias)) = names.alias(opener, path) else {
            return false;
        };
        let below = format!("{}/", alias.stored);
        alias.path == *path
            && opener.stat(path).is_ok_and(|stat| stat.is_dir())
            && !self.entries.iter().any(|entry| {
                (entry.path == alias.stored || entry.path.starts_with(&below))
                    && !entry.row.is_empty()
            })
    }

    /// What no directory listed any more is gone.
    fn settle_unvisited(&mut self) {
        let mut opener = Opener::new(self.input.root);
        let mut names = Names::default();
        for index in 0..self.rows {
            let Entry { row, visited, .. } = &self.entries[index];
            let (mark, visited) = (row.mark, *visited);
            if !mark.not_storable() {
                if !visited {
                    if self.is_still_there(index, &mut opener, &mut names) {
                        self.entries[index].held = true;
                        self.unsettled = true;
                        continue;
                    }
                    self.set_seen(index, None);
                    if mark == Mark::Wanted {
                        self.entries[index].row.mark = Mark::None;
                        self.entries[index].touched = true;
                    }
                }
                continue;
            }
            let path = self.entries[index].path.clone();
            let parent = split(&path).0;
            let parent_missing = self
                .find(parent)
                .is_some_and(|parent| self.entries[parent].row.mark.not_storable());
            let free = mark == Mark::NameTaken
                && !parent_missing
                && self.has_room(index, &mut opener, &mut names);
            if visited || free {
                let row = &mut self.entries[index].row;
                row.mark = if visited { Mark::None } else { Mark::Again };
                if free {
                    row.common = None;
                }
                self.entries[index].touched = true;
                self.changed = true;
            } else if !parent_missing {
                let is_directory = self.entries[index].row.common == Some(Content::Directory);
                let files = self.below(&path).filter(|below| {
                    let common = self.entries[*below].row.common;
                    common.is_some_and(Content::is_file)
                });
                let files = files.count() as u32 + u32::from(!is_directory);
                self.left.push(Left {
                    path,
                    reason: LeftBehindReason::NotStorable,
                    is_directory,
                    files: Some(files),
                    unreported: false,
                });
            }
        }
    }
}

#[cfg(test)]
pub(super) const UNLISTED: &str = "left out by the listing";

/// Files that a thread takes at a time.
const READS_PER_TURN: usize = 16;

pub(super) enum Found {
    File {
        stat: EntryStat,
        digest: ContentDigest,
        settled: bool,
    },
    Gone,
    /// It changed while it was read.
    Moving,
    Unreadable,
}

/// Opens entries by their path in the folder, one directory after the other
/// and never through a link. Keeps the last directory, since neighbours
/// usually follow each other.
pub(super) struct Opener<'a> {
    root: &'a Directory,
    last: Option<(String, Directory)>,
}

impl<'a> Opener<'a> {
    pub fn new(root: &'a Directory) -> Self {
        Self { root, last: None }
    }

    pub fn directory(&mut self, path: &str) -> io::Result<&Directory> {
        if path.is_empty() {
            return Ok(self.root);
        }
        if self.last.as_ref().is_none_or(|(last, _)| last != path) {
            self.last = None;
            let mut directory: Option<Directory> = None;
            for name in path.split('/') {
                let parent = directory.as_ref().unwrap_or(self.root);
                directory = Some(parent.child(name.as_ref())?);
            }
            self.last = directory.map(|directory| (path.to_owned(), directory));
        }
        Ok(&self.last.as_ref().expect("opened above").1)
    }

    /// Forgets the directory: it may have been removed or replaced.
    pub fn forget(&mut self) {
        self.last = None;
    }

    pub fn stat(&mut self, path: &str) -> io::Result<EntryStat> {
        let (parent, name) = split(path);
        self.directory(parent)?.stat(name.as_ref())
    }

    /// Nothing is in the way of the name, but its directory is there.
    fn is_free(&mut self, path: &str) -> bool {
        let (parent, name) = split(path);
        self.directory(parent).is_ok_and(|parent| {
            parent
                .stat(name.as_ref())
                .is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
        })
    }

    pub fn open(&mut self, path: &str) -> io::Result<std::fs::File> {
        let (parent, name) = split(path);
        self.directory(parent)?.open_read(name.as_ref())
    }

    /// Reads a file, once more if it changes meanwhile.
    pub fn read_settled(&mut self, path: &str, buffer: &mut [u8]) -> Found {
        for _ in 0..2 {
            match self.read(path, buffer) {
                Ok(Some((stat, digest, settled))) => {
                    return Found::File {
                        stat,
                        digest,
                        settled,
                    };
                }
                Ok(None) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Found::Gone,
                // A directory or a link took its place just now.
                Err(error) if is_not_directory(&error) => return Found::Moving,
                Err(_) => return Found::Unreadable,
            }
        }
        Found::Moving
    }

    fn read(
        &mut self,
        path: &str,
        buffer: &mut [u8],
    ) -> io::Result<Option<(EntryStat, ContentDigest, bool)>> {
        let begun = SystemTime::now();
        let mut file = self.open(path)?;
        let read = hash_file(&mut file, buffer, || false)?;
        Ok(read.map(|(stat, digest)| (stat, digest, is_settled(&stat, begun))))
    }
}

/// The file had not changed for a while when somebody looked at it at `when`.
fn is_settled(stat: &EntryStat, when: SystemTime) -> bool {
    // The system sets the time of the last change, and nobody can set it back
    // as they can the time of the last write. Some filesystems have none.
    let changed = if stat.changed.0 > 0 {
        stat.changed
    } else {
        stat.modified
    };
    let Ok(when) = when.duration_since(UNIX_EPOCH) else {
        return false;
    };
    let when = when.saturating_sub(SETTLE);
    changed < (when.as_secs() as i64, i64::from(when.subsec_nanos()))
}

/// Whether the file is executable, or on a system that cannot store it, what
/// the common state says.
pub(super) fn executable(record: &Record, common: Option<Content>, stat: &EntryStat) -> bool {
    if cfg!(windows) || record.no_executables {
        matches!(
            common,
            Some(Content::File {
                executable: true,
                ..
            })
        )
    } else {
        stat.executable()
    }
}

/// A temporary entry of the daemon, by its name.
pub(super) fn is_stage(name: &str) -> bool {
    let rest = name.strip_prefix(STAGE_PREFIX);
    let is_own = |rest: &str| rest.len() == 32 && rest.bytes().all(|byte| byte.is_ascii_hexdigit());
    // Those of `fs/writeFile` come and go by themselves.
    rest.is_some_and(is_own) || is_write_stage(name)
}

fn sorted_names(directory: &Directory) -> io::Result<Vec<OsString>> {
    let mut names = directory.names()?;
    // Some systems leave out a name that is renamed while they list it.
    #[cfg(test)]
    names.retain(|name| name != UNLISTED);
    names.sort_unstable_by(|left, right| right.as_encoded_bytes().cmp(left.as_encoded_bytes()));
    Ok(names)
}

/// Counts files, as far as `deadline` and `most` allow; true if there are
/// more.
pub(super) fn count_files(directory: Directory, most: u32, deadline: Instant) -> (u32, bool) {
    let mut count = 0;
    let mut stack = vec![(Arc::new(directory), None::<Vec<OsString>>)];
    let mut truncated = false;
    while let Some((directory, names)) = stack.last_mut() {
        if names.is_none() {
            *names = directory.names().ok();
        }
        let Some(name) = names.as_mut().and_then(Vec::pop) else {
            stack.pop();
            continue;
        };
        if count >= most || Instant::now() >= deadline {
            truncated = true;
            break;
        }
        match directory.stat(&name) {
            Ok(stat) if stat.is_dir() => {
                if let Ok(child) = directory.child(&name) {
                    stack.push((Arc::new(child), None));
                }
            }
            Ok(_) => count += 1,
            Err(_) => {}
        }
    }
    (count, truncated)
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poison| poison.into_inner())
}
