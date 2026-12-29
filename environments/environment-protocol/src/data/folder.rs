//! `folder/*`: folders that are kept the same as a tree the runtime has.
//!
//! The daemon knows folders, files and hashes. It does not know where a tree
//! comes from. The runtime starts everything, also the way back: it asks
//! what has changed, takes or refuses each change, and applies its own.
//!
//! # Common state
//!
//! For every entry of a folder the daemon remembers what it was when both
//! sides last agreed on it: the entry's *common state*. An entry that
//! differs from it has a *local change*. The runtime decides with it who has
//! changed a file since, and never which copy is newer.
//!
//! [`ApplyFolderChangesParams`] moves the common state, one entry at a time
//! and each in a single step. While a sync is under way, some entries are
//! ahead of others, so the folder as a whole has no `state`. The sync gives it
//! one when it finishes: a number that only grows within a connection. A
//! folder whose number is missing or not the expected one is compared
//! completely, with [`ScanFolderParams::all`].
//!
//! # One sync
//!
//! 1. `folder/scan` with a new `epoch`, page by page.
//! 2. `folder/readContent` for what the runtime takes.
//! 3. `folder/listMissing` and `folder/writeContent` for what it sends.
//! 4. `folder/apply`, the last one with `finish`.
//!
//! # Fences
//!
//! `connection` numbers the connection of a folder. A daemon that was away
//! meets a higher one and forgets the earlier; a request with a lower one is
//! `failedPrecondition` (`folderSuperseded`). `epoch` numbers the syncs of
//! one connection in the same way: the first scan of a sync takes a higher
//! one, and a slower predecessor is refused from then on, with the same reason.
//! An epoch is over once it finished. A folder that is not connected, or only
//! under a lower number, is `notFound`: connect it first.
//!
//! # What a folder never does
//!
//! It is a folder and not a mount: programs that run see files replaced one
//! by one, each as a whole. Links are neither followed nor carried over. A
//! folder that is gone was not emptied by anybody: its entries are not
//! reported as deleted, and [`FolderCondition::Fresh`] asks for a new start.
//!
//! What cannot be read or carried over is never reported as deleted either.
//! If a link, a device or a file that nobody may read is where the common state
//! has a file or a directory, the entry and everything below it keep their
//! common state, are not reported, and are named in `leftBehind`. Only with
//! `access: read` a link or device counts as if nothing was there, and
//! `folder/apply` replaces it.

use serde::{Deserialize, Serialize};

#[cfg(feature = "schema")]
use crate::ids::GENERAL_ID_PATTERN;
use crate::{
    bytes::ByteChunk,
    data::fs::{StrictTreeContent, TreeContent},
    paths::{ContentDigest, EnvironmentPath, TreePath},
    serde_util::is_false,
};

/// What may cross in which direction.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub enum FolderAccess {
    /// The runtime's tree comes to the machine. Changed files are put back,
    /// and entries that exist only on the machine are left alone: a scan
    /// does not report them, unless one was in the way of a change.
    Read,
    /// Changes on the machine also go back.
    Edit,
}

/// Limits of one folder, chosen by the runtime.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FolderLimits {
    /// Most entries the folder may have in common, at most
    /// `limits.folder.maxEntries`.
    pub max_entries: u32,
    /// New files below one directory, and new bytes, from which on they are
    /// held back instead of reported.
    pub max_new_files: u32,
    pub max_new_bytes: u64,
    /// A larger file is held back, at most `limits.folder.maxFileBytes`.
    pub max_file_bytes: u64,
}

/// `folder/connect` params. Repeating it with the same `connection` changes
/// the access, the patterns and the limits; the path stays.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ConnectFolderParams {
    /// Caller-chosen, unique on this daemon.
    #[cfg_attr(
        feature = "schema",
        schemars(length(min = 1, max = 128), pattern(GENERAL_ID_PATTERN))
    )]
    pub folder_id: String,
    pub connection: u64,
    /// Where the folder is. A relative one starts at `defaultCwd`. It must not
    /// overlap another folder, or hold the daemon's own files. It is made if it
    /// does not exist yet.
    pub path: FolderPath,
    /// Take a directory with content as it is; the folder is `fresh`. For a
    /// connection that this daemon does not remember although it had it.
    /// Without this, the first connect of a directory that is not empty is
    /// `failedPrecondition` (`notEmpty`).
    #[serde(default, skip_serializing_if = "is_false")]
    pub adopt: bool,
    pub access: FolderAccess,
    /// Patterns in the syntax of a `.gitignore`, after those of the
    /// machine's own files: an entry they match that the common state does
    /// not have stays on the machine only. `!pattern` brings one back, here
    /// and in `.lightspeedignore` also one that is `generated` or `tooManyNew`.
    /// What is in a directory that is brought back comes with it. As in Git,
    /// nothing comes back from below an excluded directory: bring the directory
    /// back first. At most 1000 patterns.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub patterns: Vec<String>,
    pub limits: FolderLimits,
}

/// Where a folder goes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum FolderPath {
    Absolute {
        path: EnvironmentPath,
    },
    /// Below the daemon's `defaultCwd`.
    Relative {
        path: TreePath,
    },
}

/// Whether both sides can go on from where they were.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "schema", schemars(extend("x-lightspeed-unknown-value" = "unknown")))]
#[serde(rename_all = "camelCase")]
pub enum FolderCondition {
    /// The common state is known.
    Known,
    /// There is none: the folder is new, was replaced or removed as a whole, or
    /// the daemon lost its memory. What is in it now counts as local. It stays
    /// so until the first sync finishes. An entry that already reports a
    /// common state has it from a sync that was interrupted.
    Fresh,
    /// It cannot be read or written at the moment; `message` says why.
    Unavailable,
    /// A condition this side does not know yet; treat it as `unavailable`.
    #[serde(other)]
    Unknown,
}

/// One connected folder as the daemon has it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct FolderStatus {
    pub folder_id: String,
    pub connection: u64,
    /// The highest `epoch` seen.
    pub epoch: u64,
    pub path: EnvironmentPath,
    pub access: FolderAccess,
    pub condition: FolderCondition,
    /// The number the last finished sync gave; absent while one is under way,
    /// after one was interrupted, and for a `fresh` folder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<u64>,
    /// Another number whenever a comparison finds that something in the folder
    /// is not as the last one left it: an entry, what stays behind, or the
    /// condition. What `folder/apply` does itself does not count. To miss
    /// nothing, wait with the number of the last scan and not with one of a
    /// later answer. See `folder/wait`.
    pub change_count: u64,
    /// Changes are noticed as they happen. Otherwise the daemon compares after
    /// each command and from time to time.
    #[serde(default, skip_serializing_if = "is_false")]
    pub watched: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// `folder/list` params.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ListFoldersParams {}

/// `folder/list` response: every connected folder.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ListFoldersResponse {
    pub folders: Vec<FolderStatus>,
}

/// `folder/disconnect` params. The directory stays as an ordinary one. An
/// unknown folder is fine.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DisconnectFolderParams {
    pub folder_id: String,
    /// A folder connected under a higher number is left as it is.
    pub connection: u64,
}

/// `folder/disconnect` response.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct DisconnectFolderResponse {}

/// What a caller of `folder/wait` knows of one folder.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AwaitedFolder {
    pub folder_id: String,
    pub connection: u64,
    /// The one of the last scan.
    pub change_count: u64,
}

/// `folder/wait` params: wait until one of the folders has another
/// `changeCount`, and nothing was written to it for `settleMs`. A folder that
/// keeps changing is reported after ten times that. Waiting does not count as use.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WaitFoldersParams {
    pub folders: Vec<AwaitedFolder>,
    pub settle_ms: u64,
    /// At most `limits.maxWaitMs`.
    pub wait_ms: u64,
}

/// `folder/wait` response: the folders with another `changeCount`, or that
/// are not connected under that number any more (left out of `folders`,
/// named in `gone`). Both empty once the time is over.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct WaitFoldersResponse {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub folders: Vec<FolderStatus>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gone: Vec<String>,
}

/// `folder/scan` params. Without `cursor`, compares the folder now: what was
/// written before the request is in the answer. A cursor whose comparison is
/// gone is `expired`: start again without one.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ScanFolderParams {
    pub folder_id: String,
    pub connection: u64,
    /// Makes this the epoch of the folder.
    pub epoch: u64,
    /// Report every entry, also those without a local change. One with a common
    /// state that stays behind, such as a `notStorable` or `unreadable` one, is
    /// reported as if it was unchanged.
    #[serde(default, skip_serializing_if = "is_false")]
    pub all: bool,
    /// Somebody relies on it that every change is taken now, such as before a
    /// folder is disconnected. Files that change too often are reported as well.
    /// Whether that was everything, `unreportedCount` of the answer says.
    #[serde(default, skip_serializing_if = "is_false")]
    pub complete: bool,
    /// The next page of an earlier comparison, which the next one ends.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    /// Most entries to return, at most `limits.folder.maxPageEntries`. There
    /// are fewer if the message would become too large.
    pub limit: u32,
}

/// One entry of a comparison. With neither `common` nor `current`, the machine
/// could not store the entry before and can now: it needs it again.
///
/// A directory without a common state is reported if it is empty or something
/// in it is reported too, and not if everything in it stays behind.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct FolderEntry {
    pub path: TreePath,
    /// The common state; absent if the entry has none. Files have a digest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub common: Option<TreeContent>,
    /// What is there now; absent if nothing is. Files have a digest. On a system
    /// that cannot store whether a file is executable, that is what the
    /// common state says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current: Option<TreeContent>,
}

/// Why entries stay on the machine only.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "schema", schemars(extend("x-lightspeed-unknown-value" = "unknown")))]
#[serde(rename_all = "camelCase")]
pub enum LeftBehindReason {
    /// Generated by its own mark: `.git`, `node_modules`, `__pycache__`, a
    /// directory with `pyvenv.cfg` or `CACHEDIR.TAG`, or a file that a system
    /// writes by itself, `.DS_Store` or `Thumbs.db`.
    Generated,
    /// `.gitignore`, `.lightspeedignore` or the patterns of the folder.
    Ignored,
    /// More new files or bytes than the limits allow. Held back until somebody
    /// excludes them or lets them through.
    TooManyNew,
    /// Larger than `maxFileBytes`.
    TooLarge,
    /// Rewritten again and again. It is sent less often. Only with `access:
    /// edit`: a folder that only receives reports such a file with every scan,
    /// and only `changeCount` says less often that it changed.
    ChangesTooOften,
    /// A symlink, device, socket or pipe.
    NotAFile,
    /// A name that a tree cannot hold.
    UnsupportedName,
    /// The user of the daemon may not read it, or another program holds it.
    Unreadable,
    /// Entries of the runtime that this machine cannot store, such as two
    /// names that differ only in upper and lower case.
    NotStorable,
    /// A reason this side does not know yet.
    #[serde(other)]
    Unknown,
}

/// A file or a whole directory that stays on the machine only.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct LeftBehind {
    /// The topmost entry with this reason. If many files directly in a directory
    /// have the same one, it is that directory, `.` for the folder itself. In the
    /// spelling of a tree path, with characters replaced that one cannot have.
    pub path: String,
    pub reason: LeftBehindReason,
    /// Files below it, or 1. Counted up to `limits.folder.maxCountedFiles`.
    pub file_count: u32,
    /// The count stopped there.
    #[serde(default, skip_serializing_if = "is_false")]
    pub file_count_truncated: bool,
    /// Both sides have had this entry or something below it, and what it is now
    /// is not reported: it counts in `unreportedCount`. These come first.
    #[serde(default, skip_serializing_if = "is_false")]
    pub unreported_change: bool,
}

/// `folder/scan` response.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ScanFolderResponse {
    pub status: FolderStatus,
    /// In the byte order of their paths. None if the folder is `unavailable`.
    pub entries: Vec<FolderEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    /// With the first page: everything that is left behind, at most
    /// `limits.folder.maxLeftBehind` with the largest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub left_behind: Vec<LeftBehind>,
    /// With the first page: entries of the common state that are not in
    /// `entries` although they have a local change, or nobody can tell whether
    /// they have one. Their version on the machine would be lost if it was
    /// replaced now. `notStorable` ones do not count: there is nothing here.
    #[serde(default, skip_serializing_if = "crate::serde_util::is_zero_u32")]
    pub unreported_count: u32,
}

/// Content of one file, by the digest that a scan reported. Only a file that
/// a scan can report has one.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WantedContent {
    pub path: TreePath,
    pub digest: ContentDigest,
    #[serde(default, skip_serializing_if = "crate::serde_util::is_zero_u64")]
    pub offset: u64,
}

/// `folder/readContent` params: many small files, or a part of a large one.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ReadFolderContentParams {
    pub folder_id: String,
    pub connection: u64,
    /// At least one, at most `limits.folder.maxPageEntries`.
    pub files: Vec<WantedContent>,
    /// Most bytes over all files, at least 1, at most
    /// `limits.folder.maxContentBytes`.
    pub max_bytes: u64,
}

/// A part of a file, or why there is none.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "schema", schemars(extend("x-lightspeed-unknown-value" = "unknown")))]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum FolderContent {
    /// Bytes from the wanted offset. The receiver checks the digest of the
    /// whole file, since it can change between two parts.
    Data {
        data: ByteChunk,
        /// There is more after these bytes.
        #[serde(default, skip_serializing_if = "is_false")]
        truncated: bool,
    },
    /// The file is not what the scan reported any more.
    Changed {},
    /// An answer this side does not know yet; treat it as `changed`.
    #[serde(other)]
    Unknown,
}

/// `folder/readContent` response: one answer for each file from the
/// beginning of the request, until `maxBytes` is reached. At least one.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ReadFolderContentResponse {
    pub contents: Vec<FolderContent>,
}

/// `folder/listMissing` params.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ListMissingContentParams {
    pub folder_id: String,
    pub connection: u64,
    /// At most `limits.folder.maxPageEntries`.
    pub digests: Vec<ContentDigest>,
}

/// `folder/listMissing` response: those the daemon neither has in the folder
/// nor received before. For the others, `folder/apply` finds the content also
/// after it has replaced or removed their file itself. If somebody else did, it
/// is `missingContent`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ListMissingContentResponse {
    pub digests: Vec<ContentDigest>,
    /// Those of `digests` of which a beginning is here, from a sync that was
    /// interrupted. The others have to be sent from the start.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub partial: Vec<PartialContent>,
}

/// A content that has not arrived completely.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct PartialContent {
    pub digest: ContentDigest,
    /// Everything before it is here. Go on from there.
    pub offset: u64,
}

/// Content for a later or the same `folder/apply`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ContentPart {
    pub digest: ContentDigest,
    /// Size of the whole content.
    pub size_bytes: u64,
    /// The parts of one content may come in any order, several at the same
    /// time, and also again.
    #[serde(default, skip_serializing_if = "crate::serde_util::is_zero_u64")]
    pub offset: u64,
    pub data: ByteChunk,
}

/// `folder/writeContent` params: many small contents, or a part of a large
/// one. The daemon keeps them until a sync finishes, also over a restart. One
/// whose change was not made stays longer, within bounds, so that the next sync
/// need not send it again: ask with `folder/listMissing`. If too much waits to be
/// used, others make room for the new ones, and their changes are
/// `missingContent`: send these again, one after the other.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WriteFolderContentParams {
    pub folder_id: String,
    pub connection: u64,
    pub epoch: u64,
    /// At most `limits.folder.maxPageEntries`, and
    /// `limits.folder.maxContentBytes` of data together.
    pub parts: Vec<ContentPart>,
}

/// `folder/writeContent` response. A complete content that does not have its
/// digest is `failedPrecondition` (`digestMismatch`), and is dropped.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct WriteFolderContentResponse {}

/// What an entry has to be for a change to be made.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum ExpectedEntry {
    /// It has no local change.
    Common {},
    /// It is this, as a scan reported it.
    Entry {
        #[serde(deserialize_with = "strict_tree_content")]
        content: TreeContent,
    },
    /// Nothing is there.
    Absent {},
}

/// One entry to change. It counts as made if the entry is `target` already.
///
/// If `expected` says the same as `target`, an `entry` with this content or
/// `absent` without a target, both sides have had it. Then only the common state
/// moves, whatever is on the disk now: that is the next local change.
///
/// The common state is always a tree: the directories around an entry that gets
/// one get it too.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FolderChange {
    pub path: TreePath,
    pub expected: ExpectedEntry,
    /// What it becomes, on the disk and in the common state; absent removes it.
    /// Files have a digest. Missing parent directories are made, and have a
    /// common state too. A directory is removed if it is empty. If it holds
    /// something without a common state, it stays on the disk and only leaves
    /// the common state; if an entry below has one, it is `changed`. A file can
    /// take the place of an empty directory, and a directory that of a file. If
    /// a directory in the place of a file holds only entries that stay on the
    /// machine, it is `refused`: they are not destroyed for it.
    ///
    /// Where upper and lower case are the same, what is there under another
    /// spelling is another entry, and the change is `notStorable`. Only what
    /// nobody needs under that name gets the one of the change: a directory that
    /// scans do not report, and with `access: read` what was renamed here.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "strict_optional_tree_content"
    )]
    pub target: Option<TreeContent>,
}

/// `folder/apply` params: changes, each made in a single step or not at all. The
/// first one of an epoch takes the folder's `state` away.
///
/// They are made in this order. So what is in a directory is removed before the
/// directory, and an entry before another one that needs its place, also if
/// their names differ only in upper and lower case. For everything else it is
/// better to remove last: a removed file can be the content of another.
///
/// Needs a scan with this `epoch`. If the folder was removed or replaced since,
/// nothing is changed, and the answer is `failedPrecondition`
/// (`folderNotReady`): scan again.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ApplyFolderChangesParams {
    pub folder_id: String,
    pub connection: u64,
    pub epoch: u64,
    /// At most `limits.folder.maxPageEntries`.
    pub changes: Vec<FolderChange>,
    /// Finish the sync: the folder has this state, which must be higher than any
    /// before, and the epoch is over. Entries that were not changed keep their
    /// earlier common state and are reported again. Allowed without changes.
    /// Repeating the request that finished an epoch answers the same.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finish: Option<u64>,
}

/// Why a change was not made.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "schema", schemars(extend("x-lightspeed-unknown-value" = "unknown")))]
#[serde(rename_all = "camelCase")]
pub enum NotAppliedReason {
    /// The entry is not what was expected. The common state stays. If a file
    /// or directory is there that stayed behind because of a pattern or limit,
    /// scans report it from now on.
    Changed,
    /// The daemon does not have the content. The common state stays.
    MissingContent,
    /// This machine cannot store the entry. It is in the common state from now on,
    /// is reported as `notStorable` and not as deleted.
    NotStorable,
    /// The system refused, for example because another program holds the file, or
    /// a link is in the way. The common state stays.
    Refused,
    /// A reason this side does not know yet; treat it as `refused`.
    #[serde(other)]
    Unknown,
}

/// A change that was not made.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct NotApplied {
    /// Its place in `changes`.
    pub index: u32,
    pub reason: NotAppliedReason,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// `folder/apply` response.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ApplyFolderChangesResponse {
    pub status: FolderStatus,
    /// All others were made.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub not_applied: Vec<NotApplied>,
}

/// A folder that a command relies on; see
/// [`CommandSpec::folders`](crate::data::exec::CommandSpec::folders).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RequiredFolder {
    pub folder_id: String,
    pub connection: u64,
    /// The folder's `state` must be this or higher. With `access: read`, it must
    /// also have no local change to an entry of its common state.
    pub state: u64,
}

fn strict_tree_content<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<TreeContent, D::Error> {
    StrictTreeContent::deserialize(deserializer)
}

fn strict_optional_tree_content<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<TreeContent>, D::Error> {
    #[derive(Deserialize)]
    struct Strict(#[serde(with = "StrictTreeContent")] TreeContent);
    Ok(Option::<Strict>::deserialize(deserializer)?.map(|Strict(content)| content))
}
