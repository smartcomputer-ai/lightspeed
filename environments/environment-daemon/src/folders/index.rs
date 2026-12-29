//! What the daemon remembers of one folder: a small database of its own.
//!
//! One row per entry says what both sides last agreed on, and what the last
//! comparison saw, with the size and times that tell whether a file has to be
//! read again. It is not in the daemon's record database because one
//! transaction here can hold tens of thousands of rows, and a command that
//! starts must not wait for it.
//!
//! Commits survive the daemon and not a loss of power, which may drop the
//! newest ones. Files therefore reach the disk before the rows that describe
//! them.

use std::{collections::HashSet, path::Path, time::Duration};

use environment_protocol::{
    data::{
        folder::{FolderAccess, FolderLimits, FolderPath, NotApplied},
        fs::TreeContent,
    },
    paths::{ContentDigest, EnvironmentPath},
};
use rusqlite::{
    Connection, ErrorCode, OptionalExtension, Transaction, TransactionBehavior, params,
};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::filesystem::EntryStat;

const DATABASE: &str = "index.sqlite3";
/// A database of another version is dropped: its folder starts anew.
const SCHEMA_VERSION: i64 = 3;
const SCHEMA: &str = "
    CREATE TABLE folder (id INTEGER PRIMARY KEY CHECK(id = 0), record TEXT NOT NULL);
    CREATE TABLE entries (
        path TEXT PRIMARY KEY, common BLOB, seen BLOB, mark INTEGER NOT NULL DEFAULT 0
    ) WITHOUT ROWID;
    CREATE TABLE intents (
        path TEXT PRIMARY KEY, staged TEXT NOT NULL, target BLOB NOT NULL
    ) WITHOUT ROWID;
    CREATE TABLE received (
        digest BLOB PRIMARY KEY, size INTEGER NOT NULL, segment INTEGER,
        position INTEGER, kept_ms INTEGER
    ) WITHOUT ROWID;
";

/// An entry as both sides describe it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Content {
    Directory,
    File {
        size: u64,
        executable: bool,
        digest: ContentDigest,
    },
}

const CONTENT_BYTES: usize = 41;

impl Content {
    /// `None` for a file without a digest.
    pub fn from_wire(content: &TreeContent) -> Option<Self> {
        Some(match content {
            TreeContent::Directory {} => Self::Directory,
            TreeContent::File {
                size_bytes,
                executable,
                digest,
            } => Self::File {
                size: *size_bytes,
                executable: *executable,
                digest: (*digest)?,
            },
        })
    }

    pub fn to_wire(self) -> TreeContent {
        match self {
            Self::Directory => TreeContent::Directory {},
            Self::File {
                size,
                executable,
                digest,
            } => TreeContent::File {
                size_bytes: size,
                executable,
                digest: Some(digest),
            },
        }
    }

    pub fn is_file(self) -> bool {
        matches!(self, Self::File { .. })
    }

    pub fn digest(self) -> Option<ContentDigest> {
        match self {
            Self::Directory => None,
            Self::File { digest, .. } => Some(digest),
        }
    }

    fn encode(self) -> Vec<u8> {
        let (kind, size, digest) = match self {
            Self::Directory => (0, 0, ContentDigest::from_sha256([0; 32])),
            Self::File {
                size,
                executable,
                digest,
            } => (1 + u8::from(executable), size, digest),
        };
        let mut bytes = Vec::with_capacity(CONTENT_BYTES);
        bytes.push(kind);
        bytes.extend(size.to_le_bytes());
        bytes.extend(digest.sha256());
        bytes
    }

    fn decode(bytes: &[u8]) -> Option<Self> {
        let size = u64::from_le_bytes(bytes.get(1..9)?.try_into().ok()?);
        let digest = ContentDigest::from_sha256(bytes.get(9..CONTENT_BYTES)?.try_into().ok()?);
        match bytes[0] {
            0 => Some(Self::Directory),
            kind @ (1 | 2) => Some(Self::File {
                size,
                executable: kind == 2,
                digest,
            }),
            _ => None,
        }
    }
}

/// Size, times and inode of a file when it was read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Stamp {
    size: u64,
    ino: u128,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl Stamp {
    pub fn of(stat: &EntryStat) -> Self {
        Self {
            size: stat.size,
            ino: stat.ino,
            modified: stat.modified,
            changed: stat.changed,
        }
    }
}

/// An entry as the last comparison saw it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Seen {
    pub content: Content,
    /// Of a file. `None` has it read again.
    pub stamp: Option<Stamp>,
    /// The file was old enough when it was read. Otherwise it may have changed
    /// again within the same moment, without another size or time.
    pub settled: bool,
}

impl Seen {
    fn encode(self) -> Vec<u8> {
        let mut bytes = self.content.encode();
        if let Some(stamp) = self.stamp {
            bytes.push(u8::from(self.settled));
            bytes.extend(stamp.size.to_le_bytes());
            bytes.extend(stamp.ino.to_le_bytes());
            for part in [
                stamp.modified.0,
                stamp.modified.1,
                stamp.changed.0,
                stamp.changed.1,
            ] {
                bytes.extend(part.to_le_bytes());
            }
        }
        bytes
    }

    fn decode(bytes: &[u8]) -> Option<Self> {
        let content = Content::decode(bytes)?;
        let rest = &bytes[CONTENT_BYTES..];
        let mut seen = Self {
            content,
            stamp: None,
            settled: false,
        };
        if rest.len() == 57 {
            let part = |at: usize| i64::from_le_bytes(rest[at..at + 8].try_into().expect("8"));
            seen.settled = rest[0] == 1;
            seen.stamp = Some(Stamp {
                size: part(1) as u64,
                ino: u128::from_le_bytes(rest[9..25].try_into().expect("16")),
                modified: (part(25), part(33)),
                changed: (part(41), part(49)),
            });
        }
        Some(seen)
    }
}

/// What else is known of an entry.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Mark {
    #[default]
    None,
    /// Common, but the name of another entry here is in the way.
    NameTaken,
    /// Common, but this system has no such names.
    NameUnsupported,
    /// No common state, but the runtime has something at this place: no
    /// pattern or limit leaves it behind.
    Wanted,
    /// Was `NameTaken`, and the name is free now.
    Again,
}

impl Mark {
    pub fn not_storable(self) -> bool {
        matches!(self, Self::NameTaken | Self::NameUnsupported)
    }

    fn from_stored(value: i64) -> Self {
        match value {
            1 => Self::NameTaken,
            2 => Self::NameUnsupported,
            3 => Self::Wanted,
            4 => Self::Again,
            _ => Self::None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Row {
    pub common: Option<Content>,
    pub seen: Option<Seen>,
    pub mark: Mark,
}

impl Row {
    /// Both sides know something at this place, so patterns and limits do not
    /// apply to it.
    pub fn is_known(&self) -> bool {
        self.common.is_some() || self.mark == Mark::Wanted
    }

    pub fn is_empty(&self) -> bool {
        self.common.is_none() && self.seen.is_none() && self.mark == Mark::None
    }

    pub fn current(&self) -> Option<Content> {
        self.seen.map(|seen| seen.content)
    }
}

/// What tells a directory apart from another one at its place.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct RootIdentity {
    dev: u64,
    ino_high: u64,
    ino_low: u64,
    birth_ms: Option<i64>,
}

impl RootIdentity {
    pub fn of(stat: &EntryStat) -> Self {
        Self {
            dev: stat.dev,
            ino_high: (stat.ino >> 64) as u64,
            ino_low: stat.ino as u64,
            birth_ms: stat.birth_ms,
        }
    }

    /// Device numbers can be others after a restart, so the time of birth
    /// decides where there is one.
    pub fn is(&self, other: &Self) -> bool {
        (self.ino_high, self.ino_low) == (other.ino_high, other.ino_low)
            && match (self.birth_ms, other.birth_ms) {
                (Some(left), Some(right)) => left == right,
                _ => self.dev == other.dev,
            }
    }
}

/// The folder itself.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Record {
    pub folder_id: String,
    pub connection: u64,
    /// As the runtime wrote it.
    pub requested: FolderPath,
    pub path: EnvironmentPath,
    pub access: FolderAccess,
    pub patterns: Vec<String>,
    pub limits: FolderLimits,
    pub epoch: u64,
    /// The epoch is over.
    pub finished: bool,
    pub state: Option<u64>,
    pub highest_state: u64,
    pub fresh: bool,
    /// `None` until the directory exists.
    pub identity: Option<RootIdentity>,
    /// The filesystem ignores whether a file is executable.
    pub no_executables: bool,
    /// What the request that finished the epoch was answered.
    pub finish: Option<Finish>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Finish {
    pub fingerprint: String,
    pub not_applied: Vec<NotApplied>,
}

/// A file that is about to be renamed to its place.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Intent {
    pub path: String,
    /// Its name next to the target until then.
    pub staged: String,
    pub target: Content,
}

/// Where a received content is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Stored {
    pub size: u64,
    /// The shared file and where it begins there; `None` for one in a file of its
    /// own.
    pub place: Option<(u64, u64)>,
    /// When a sync finished without having used it, for the first time.
    pub kept_ms: Option<u64>,
}

pub(super) struct Index {
    connection: Connection,
}

/// Why an index cannot be opened.
#[derive(Debug, Error)]
pub(super) enum OpenError {
    /// It is damaged or of another version: nobody can use it any more.
    #[error("{0}")]
    Useless(String),
    /// Something is in the way now, such as a full disk.
    #[error("{0}")]
    Passing(String),
}

impl From<rusqlite::Error> for OpenError {
    fn from(error: rusqlite::Error) -> Self {
        match error.sqlite_error_code() {
            Some(ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase) => {
                Self::Useless(error.to_string())
            }
            _ => Self::Passing(error.to_string()),
        }
    }
}

impl Index {
    /// Opens the database in `directory`, or starts an empty one if it has
    /// none that is usable.
    pub fn open(directory: &Path) -> rusqlite::Result<Self> {
        let mut connection = Connection::open(directory.join(DATABASE))?;
        connection.set_transaction_behavior(TransactionBehavior::Immediate);
        connection.busy_timeout(Duration::from_secs(5))?;
        connection.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA journal_size_limit = 33554432;",
        )?;
        let damage: String =
            connection.pragma_query_value(None, "quick_check", |row| row.get(0))?;
        if damage != "ok" {
            // Its folder is forgotten, and begins anew with the next connect.
            return Err(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CORRUPT),
                Some(damage),
            ));
        }
        let version: i64 = connection.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if version != SCHEMA_VERSION {
            let transaction = connection.transaction()?;
            let tables: Vec<String> = transaction
                .prepare("SELECT name FROM sqlite_schema WHERE type = 'table'")?
                .query_map([], |row| row.get(0))?
                .collect::<Result<_, _>>()?;
            for table in tables {
                transaction.execute_batch(&format!("DROP TABLE \"{table}\""))?;
            }
            transaction.execute_batch(SCHEMA)?;
            transaction.pragma_update(None, "user_version", SCHEMA_VERSION)?;
            transaction.commit()?;
        }
        Ok(Self { connection })
    }

    /// As if the disk was full.
    #[cfg(test)]
    pub fn refuse_writes(&self, refuse: bool) {
        self.connection
            .pragma_update(None, "query_only", refuse)
            .unwrap();
    }

    /// Lets go of the database, so that its files can be removed: Windows
    /// refuses that as long as they are open.
    pub fn close(&mut self) -> rusqlite::Result<()> {
        self.connection = Connection::open_in_memory()?;
        Ok(())
    }

    pub fn record(&self) -> rusqlite::Result<Option<Record>> {
        let stored: Option<String> = self
            .connection
            .query_row("SELECT record FROM folder", [], |row| row.get(0))
            .optional()?;
        Ok(stored.and_then(|record| serde_json::from_str(&record).ok()))
    }

    /// Several changes in one step.
    pub fn write<T>(
        &mut self,
        change: impl FnOnce(&Writer<'_>) -> rusqlite::Result<T>,
    ) -> rusqlite::Result<T> {
        let transaction = self.connection.transaction()?;
        let result = change(&Writer(&transaction))?;
        transaction.commit()?;
        Ok(result)
    }

    /// Every entry, in the byte order of the paths.
    pub fn rows(&self) -> rusqlite::Result<Vec<(String, Row)>> {
        let mut statement = self
            .connection
            .prepare_cached("SELECT path, common, seen, mark FROM entries ORDER BY path")?;
        let rows = statement.query_map([], |row| Ok((row.get(0)?, decode_row(row, 1)?)))?;
        rows.collect()
    }

    pub fn row(&self, path: &str) -> rusqlite::Result<Row> {
        self.connection
            .prepare_cached("SELECT common, seen, mark FROM entries WHERE path = ?1")?
            .query_row([path], |row| decode_row(row, 0))
            .optional()
            .map(Option::unwrap_or_default)
    }

    /// Entries with a common state.
    pub fn common_count(&self) -> rusqlite::Result<u32> {
        self.connection.query_row(
            "SELECT COUNT(*) FROM entries WHERE common IS NOT NULL",
            [],
            |row| row.get(0),
        )
    }

    /// Whether a comparison saw something below the directory `path` that a scan
    /// reports.
    pub fn has_seen_below(&self, path: &str) -> rusqlite::Result<bool> {
        self.connection
            .prepare_cached(
                "SELECT 1 FROM entries WHERE path > ?1 || '/' AND path < ?1 || '0'
                 AND seen IS NOT NULL LIMIT 1",
            )?
            .exists([path])
    }

    /// Whether an entry is below the directory `path`, of those that `counts`
    /// accepts, and with `common` only if it has a common state.
    pub fn has_below(
        &self,
        path: &str,
        common: bool,
        counts: impl Fn(&str) -> bool,
    ) -> rusqlite::Result<bool> {
        // '0' follows '/'.
        let mut statement = self.connection.prepare_cached(if common {
            "SELECT path FROM entries WHERE path > ?1 || '/' AND path < ?1 || '0'
             AND common IS NOT NULL"
        } else {
            "SELECT path FROM entries WHERE path > ?1 || '/' AND path < ?1 || '0'"
        })?;
        let mut rows = statement.query([path])?;
        while let Some(row) = rows.next()? {
            if counts(row.get_ref(0)?.as_str()?) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Visits what every existing file holds.
    pub fn each_seen(&self, mut visit: impl FnMut(&str, Content)) -> rusqlite::Result<()> {
        let mut statement = self
            .connection
            .prepare_cached("SELECT path, seen FROM entries WHERE seen IS NOT NULL")?;
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            if let Some(content) = Content::decode(row.get_ref(1)?.as_blob()?) {
                visit(row.get_ref(0)?.as_str()?, content);
            }
        }
        Ok(())
    }

    pub fn intents(&self) -> rusqlite::Result<Vec<Intent>> {
        let mut statement = self
            .connection
            .prepare_cached("SELECT path, staged, target FROM intents")?;
        let rows = statement.query_map([], |row| {
            let target: Vec<u8> = row.get(2)?;
            Ok((row.get(0)?, row.get(1)?, Content::decode(&target)))
        })?;
        let mut intents = Vec::new();
        for row in rows {
            if let (path, staged, Some(target)) = row? {
                intents.push(Intent {
                    path,
                    staged,
                    target,
                });
            }
        }
        Ok(intents)
    }

    pub fn received(&self, digest: &ContentDigest) -> rusqlite::Result<Option<Stored>> {
        self.connection
            .prepare_cached(
                "SELECT size, segment, position, kept_ms FROM received WHERE digest = ?1",
            )?
            .query_row([digest.sha256().as_slice()], |row| stored(row, 0))
            .optional()
    }

    /// Size of the contents that have a file of their own.
    pub fn own_received_bytes(&self) -> rusqlite::Result<u64> {
        self.connection
            .prepare_cached("SELECT COALESCE(SUM(size), 0) FROM received WHERE segment IS NULL")?
            .query_row([], |row| row.get(0))
    }

    /// Shared files with a content that waits to be used.
    pub fn needed_segments(&self) -> rusqlite::Result<HashSet<u64>> {
        self.connection
            .prepare_cached("SELECT DISTINCT segment FROM received WHERE segment IS NOT NULL")?
            .query_map([], |row| row.get(0))?
            .collect()
    }

    pub fn all_received(&self) -> rusqlite::Result<Vec<(ContentDigest, Stored)>> {
        self.connection
            .prepare_cached("SELECT digest, size, segment, position, kept_ms FROM received")?
            .query_map([], |row| {
                Ok((ContentDigest::from_sha256(row.get(0)?), stored(row, 1)?))
            })?
            .collect()
    }
}

fn stored(row: &rusqlite::Row<'_>, first: usize) -> rusqlite::Result<Stored> {
    let segment: Option<u64> = row.get(first + 1)?;
    let position: Option<u64> = row.get(first + 2)?;
    Ok(Stored {
        size: row.get(first)?,
        place: segment.zip(position),
        kept_ms: row.get(first + 3)?,
    })
}

fn decode_row(row: &rusqlite::Row<'_>, first: usize) -> rusqlite::Result<Row> {
    let common = row.get_ref(first)?.as_blob_or_null()?;
    let seen = row.get_ref(first + 1)?.as_blob_or_null()?;
    Ok(Row {
        common: common.and_then(Content::decode),
        seen: seen.and_then(Seen::decode),
        mark: Mark::from_stored(row.get(first + 2)?),
    })
}

/// The changes of one transaction.
pub(super) struct Writer<'a>(&'a Transaction<'a>);

impl Writer<'_> {
    pub fn record(&self, record: &Record) -> rusqlite::Result<()> {
        self.0.execute(
            "INSERT OR REPLACE INTO folder(id, record) VALUES (0, ?1)",
            [serde_json::to_string(record).expect("records encode")],
        )?;
        Ok(())
    }

    /// Stores the row, or removes one that says nothing.
    pub fn row(&self, path: &str, row: &Row) -> rusqlite::Result<()> {
        if row.is_empty() {
            self.0
                .prepare_cached("DELETE FROM entries WHERE path = ?1")?
                .execute([path])?;
            return Ok(());
        }
        self.0
            .prepare_cached(
                "INSERT OR REPLACE INTO entries(path, common, seen, mark) VALUES (?1, ?2, ?3, ?4)",
            )?
            .execute(params![
                path,
                row.common.map(Content::encode),
                row.seen.map(Seen::encode),
                row.mark as i64,
            ])?;
        Ok(())
    }

    /// Forgets every entry: there is no common state any more.
    pub fn clear_entries(&self) -> rusqlite::Result<()> {
        self.0
            .execute_batch("DELETE FROM entries; DELETE FROM intents;")
    }

    pub fn intent(&self, intent: &Intent) -> rusqlite::Result<()> {
        self.0
            .prepare_cached(
                "INSERT OR REPLACE INTO intents(path, staged, target) VALUES (?1, ?2, ?3)",
            )?
            .execute(params![intent.path, intent.staged, intent.target.encode()])?;
        Ok(())
    }

    pub fn clear_intents(&self) -> rusqlite::Result<()> {
        self.0.execute_batch("DELETE FROM intents")
    }

    pub fn received(&self, digest: &ContentDigest, stored: Stored) -> rusqlite::Result<()> {
        self.0
            .prepare_cached(
                "INSERT OR REPLACE INTO received(digest, size, segment, position, kept_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
            )?
            .execute(params![
                digest.sha256().as_slice(),
                stored.size,
                stored.place.map(|(segment, _)| segment),
                stored.place.map(|(_, position)| position),
                stored.kept_ms,
            ])?;
        Ok(())
    }

    pub fn forget_received(&self, digest: &ContentDigest) -> rusqlite::Result<()> {
        self.0.execute(
            "DELETE FROM received WHERE digest = ?1",
            [digest.sha256().as_slice()],
        )?;
        Ok(())
    }

    pub fn forget_segment(&self, segment: u64) -> rusqlite::Result<()> {
        self.0
            .execute("DELETE FROM received WHERE segment = ?1", [segment])?;
        Ok(())
    }

    pub fn clear_received(&self) -> rusqlite::Result<()> {
        self.0.execute_batch("DELETE FROM received")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_keep_everything_they_are_given() {
        let temp = tempfile::tempdir().unwrap();
        let mut index = Index::open(temp.path()).unwrap();
        let file = Content::File {
            size: 7,
            executable: true,
            digest: ContentDigest::from_sha256([9; 32]),
        };
        let row = Row {
            common: Some(Content::Directory),
            seen: Some(Seen {
                content: file,
                stamp: Some(Stamp {
                    size: 7,
                    ino: u128::MAX - 3,
                    modified: (-5, 999),
                    changed: (1 << 40, 1),
                }),
                settled: true,
            }),
            mark: Mark::Wanted,
        };
        index.write(|writer| writer.row("a/b", &row)).unwrap();
        drop(index);
        let mut index = Index::open(temp.path()).unwrap();
        assert_eq!(index.row("a/b").unwrap(), row);
        assert!(index.row("a").unwrap().is_empty());
        index
            .write(|writer| writer.row("a/b", &Row::default()))
            .unwrap();
        assert!(index.rows().unwrap().is_empty());
    }

    #[test]
    fn below_means_below_and_not_beside() {
        let temp = tempfile::tempdir().unwrap();
        let mut index = Index::open(temp.path()).unwrap();
        let row = Row {
            common: Some(Content::Directory),
            ..Row::default()
        };
        index
            .write(|writer| {
                writer.row("a", &row)?;
                writer.row("a-b", &row)?;
                writer.row("a0", &row)
            })
            .unwrap();
        assert!(!index.has_below("a", true, |_| true).unwrap());
        index.write(|writer| writer.row("a/x", &row)).unwrap();
        assert!(index.has_below("a", true, |_| true).unwrap());
    }

    #[test]
    fn a_database_of_another_version_starts_anew() {
        let temp = tempfile::tempdir().unwrap();
        {
            let index = Index::open(temp.path()).unwrap();
            index
                .connection
                .execute_batch("INSERT INTO folder VALUES (0, '{}'); PRAGMA user_version = 99;")
                .unwrap();
        }
        assert!(
            Index::open(temp.path())
                .unwrap()
                .record()
                .unwrap()
                .is_none()
        );
    }
}
