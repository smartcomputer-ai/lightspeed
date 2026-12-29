//! The daemon's record database, `<state_dir>/envd.sqlite3`.
//!
//! Records live here: server instances with their journals and receipts, and
//! process spawn records. The identity key and `servers.json` stay files because an
//! operator provisions and inspects them.
//!
//! Each subsystem holds its own connection and chooses whether its commits
//! wait for the disk. Writers serialize on SQLite's write lock, so every
//! transaction starts as a writer and waits its turn instead of failing
//! when another connection commits first.
//!
//! One daemon owns a state directory, which [`acquire`] enforces. The
//! schema carries one version. [`connect`] brings a database of the version
//! before up to date; [`acquire`] moves one of any other version, or one
//! SQLite cannot read, aside and starts an empty one. A copy moved aside is deleted after
//! [`ANOMALY_RETENTION`].

use std::{
    fs::{File, OpenOptions},
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::Context as _;
use rusqlite::{Connection, ErrorCode, TransactionBehavior};
use thiserror::Error;

const DATABASE: &str = "envd.sqlite3";
const OWNER_LOCK: &str = "owner.lock";

/// Bumped with every change to [`SCHEMA`] or to the encoding of a stored
/// record, except for an optional member: a record without it still reads.
const SCHEMA_VERSION: i64 = 3;

/// Turns a database of the version before into one of [`SCHEMA_VERSION`].
const MIGRATION: &str = "
    DROP TABLE jobs;
    DROP TABLE transfer_inventory;
    DROP TABLE transfer_quarantine;
    DROP TABLE transfers;
";

/// What version 2 still kept in files: the output of jobs, and files under way.
const RETIRED_DIRECTORIES: [&str; 2] = ["jobs", "transfers"];

/// How long a writer waits for another connection's transaction.
const BUSY_TIMEOUT: Duration = Duration::from_secs(30);

/// The write-ahead file is cut back to this after a checkpoint, so one
/// large transaction does not keep its size for good.
const WAL_SIZE_LIMIT_BYTES: u64 = 32 * 1024 * 1024;

/// How long evidence of something that should not happen is kept: a
/// database moved aside, a quarantined record.
pub(crate) const ANOMALY_RETENTION: Duration = Duration::from_secs(30 * 24 * 60 * 60);

const ASIDE_MARK: &str = ".unusable-";

const SCHEMA: &str = "
    CREATE TABLE server_keys (
        scope INTEGER PRIMARY KEY, driver TEXT NOT NULL, name TEXT NOT NULL,
        key TEXT NOT NULL, generation INTEGER NOT NULL, instance TEXT NOT NULL,
        UNIQUE(driver, name, key)
    );
    CREATE TABLE server_instances (
        id TEXT PRIMARY KEY, request TEXT NOT NULL, state TEXT NOT NULL,
        live INTEGER NOT NULL, spawn TEXT,
        head INTEGER NOT NULL DEFAULT 0, ack INTEGER NOT NULL DEFAULT 0,
        backlog INTEGER NOT NULL DEFAULT 0 CHECK(backlog >= 0),
        stderr_end INTEGER NOT NULL DEFAULT 0,
        terminal_ms INTEGER, drained INTEGER NOT NULL DEFAULT 0,
        timed INTEGER NOT NULL DEFAULT 0,
        scope INTEGER REFERENCES server_keys(scope), generation INTEGER,
        started_by TEXT, idle_stop_ms INTEGER,
        CHECK((live = 1) = (terminal_ms IS NULL)),
        CHECK((scope IS NULL) = (generation IS NULL)),
        CHECK((scope IS NULL) = (started_by IS NULL)),
        CHECK((scope IS NULL) = (idle_stop_ms IS NULL))
    );
    CREATE INDEX server_live_instances ON server_instances(id) WHERE live = 1;
    CREATE INDEX server_ended_instances ON server_instances(terminal_ms) WHERE live = 0;
    CREATE INDEX server_keyed_instances ON server_instances(scope) WHERE scope IS NOT NULL;
    CREATE TABLE server_messages (
        id TEXT NOT NULL REFERENCES server_instances(id), seq INTEGER NOT NULL,
        body BLOB NOT NULL, received_ms INTEGER NOT NULL, written_ms INTEGER NOT NULL,
        PRIMARY KEY(id, seq)
    ) WITHOUT ROWID;
    CREATE TABLE server_sends (
        id TEXT NOT NULL REFERENCES server_instances(id), operation TEXT NOT NULL,
        fingerprint BLOB NOT NULL, outcome TEXT CHECK(outcome IN ('written','unknown')),
        head INTEGER NOT NULL,
        PRIMARY KEY(id, operation)
    ) WITHOUT ROWID;
    CREATE INDEX server_pending_sends ON server_sends(id) WHERE outcome IS NULL;
    CREATE TABLE server_diagnostics (
        id TEXT NOT NULL REFERENCES server_instances(id), end_offset INTEGER NOT NULL,
        body BLOB NOT NULL, PRIMARY KEY(id, end_offset)
    ) WITHOUT ROWID;
    CREATE TABLE server_expired (
        id TEXT PRIMARY KEY, expired_ms INTEGER NOT NULL
    ) WITHOUT ROWID;

    CREATE TABLE processes (id TEXT PRIMARY KEY, spawn TEXT NOT NULL) WITHOUT ROWID;
";

/// Whether a connection's commits wait for the disk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Durability {
    /// A commit is on disk when it returns and survives power loss.
    Synced,
    /// A commit survives the daemon. Power loss may drop the newest commits,
    /// never a part of one.
    Buffered,
}

#[derive(Debug, Error)]
pub(crate) enum StateDbError {
    #[error(transparent)]
    Sql(#[from] rusqlite::Error),
    #[error("state database has schema {found}; this daemon needs {SCHEMA_VERSION}")]
    Schema { found: i64 },
}

impl StateDbError {
    /// The database is one this daemon cannot use as it is, rather than one
    /// it failed to reach.
    fn unusable(&self) -> bool {
        match self {
            Self::Schema { .. } => true,
            Self::Sql(error) => matches!(
                error.sqlite_error_code(),
                Some(ErrorCode::NotADatabase | ErrorCode::DatabaseCorrupt)
            ),
        }
    }
}

/// The running daemon's claim on its state directory, held until dropped.
pub(crate) struct StateOwner {
    _lock: File,
}

/// Claims `state_dir` for this daemon and makes sure its database is
/// usable. A second daemon on the same directory would interrupt the
/// first one's work as if it had been left by a restart, so it is refused.
pub(crate) fn acquire(state_dir: &Path) -> anyhow::Result<StateOwner> {
    let path = state_dir.join(OWNER_LOCK);
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .with_context(|| format!("open {}", path.display()))?;
    lock.try_lock().map_err(|error| {
        anyhow::anyhow!(
            "state directory {} belongs to another running daemon: {error}",
            state_dir.display()
        )
    })?;
    remove_old_copies(state_dir);
    match connect(state_dir, Durability::Buffered) {
        Ok(_) => {}
        Err(error) if error.unusable() => {
            let aside = set_aside(state_dir).context("set the state database aside")?;
            eprintln!(
                "lightspeed-envd: {error}; moved it to {} and started an empty one",
                aside.display()
            );
            connect(state_dir, Durability::Buffered).context("create the state database")?;
        }
        Err(error) => return Err(error).context("open the state database"),
    }
    for name in RETIRED_DIRECTORIES {
        match std::fs::remove_dir_all(state_dir.join(name)) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                eprintln!("lightspeed-envd: could not remove the old directory {name}: {error}");
            }
            _ => {}
        }
    }
    Ok(StateOwner { _lock: lock })
}

/// Opens a connection, creating the schema in an empty database and bringing
/// one of the version before up to date.
pub(crate) fn connect(
    state_dir: &Path,
    durability: Durability,
) -> Result<Connection, StateDbError> {
    let mut connection = Connection::open(state_dir.join(DATABASE))?;
    connection.busy_timeout(BUSY_TIMEOUT)?;
    connection.set_transaction_behavior(TransactionBehavior::Immediate);
    let synchronous = match durability {
        Durability::Synced => "FULL",
        Durability::Buffered => "NORMAL",
    };
    connection.execute_batch(&format!(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = {synchronous};
         PRAGMA journal_size_limit = {WAL_SIZE_LIMIT_BYTES};
         PRAGMA foreign_keys = ON;"
    ))?;
    if change_to_current(schema_version(&connection)?).is_some() {
        let tx = connection.transaction()?;
        // Another connection may have changed it while this one waited.
        if let Some(change) = change_to_current(schema_version(&tx)?) {
            tx.execute_batch(change)?;
            tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        }
        tx.commit()?;
    }
    match schema_version(&connection)? {
        SCHEMA_VERSION => Ok(connection),
        found => Err(StateDbError::Schema { found }),
    }
}

/// Copies the write-ahead log into the database. It waits for the disk and
/// blocks no writer, so a subsystem whose commits must never wait turns the
/// automatic checkpoints of its connection off and calls this now and then
/// from a thread that may block.
pub(crate) fn checkpoint(state_dir: &Path) -> Result<(), StateDbError> {
    connect(state_dir, Durability::Buffered)?
        .execute_batch("PRAGMA wal_checkpoint(PASSIVE);")
        .map_err(StateDbError::from)
}

/// What a database of version `found` needs to become a current one, if it can.
fn change_to_current(found: i64) -> Option<&'static str> {
    const PREVIOUS: i64 = SCHEMA_VERSION - 1;
    match found {
        0 => Some(SCHEMA),
        PREVIOUS => Some(MIGRATION),
        _ => None,
    }
}

fn schema_version(connection: &Connection) -> rusqlite::Result<i64> {
    connection.pragma_query_value(None, "user_version", |row| row.get(0))
}

/// Renames the database and its write-ahead files so SQLite can still open
/// the copy, and returns where the database went.
fn set_aside(state_dir: &Path) -> std::io::Result<PathBuf> {
    let aside = state_dir.join(format!("{DATABASE}{ASIDE_MARK}{}", now_ms()));
    for suffix in ["", "-wal", "-shm"] {
        let from = state_dir.join(format!("{DATABASE}{suffix}"));
        let mut to = aside.clone().into_os_string();
        to.push(suffix);
        match std::fs::rename(&from, &to) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(aside)
}

/// Deletes copies [`set_aside`] made longer than [`ANOMALY_RETENTION`] ago.
fn remove_old_copies(state_dir: &Path) {
    let Ok(entries) = std::fs::read_dir(state_dir) else {
        return;
    };
    let cutoff = now_ms().saturating_sub(ANOMALY_RETENTION.as_millis());
    for entry in entries.flatten() {
        let name = entry.file_name();
        let stamp = name
            .to_str()
            .and_then(|name| name.strip_prefix(DATABASE))
            .and_then(|rest| rest.strip_prefix(ASIDE_MARK))
            .map(|rest| rest.trim_end_matches("-wal").trim_end_matches("-shm"))
            .and_then(|stamp| stamp.parse::<u128>().ok());
        if stamp.is_some_and(|stamp| stamp <= cutoff)
            && let Err(error) = std::fs::remove_file(entry.path())
        {
            eprintln!(
                "lightspeed-envd: could not remove {}: {error}",
                entry.path().display()
            );
        }
    }
}

fn now_ms() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tables(connection: &Connection) -> i64 {
        connection
            .query_row(
                "SELECT COUNT(*) FROM sqlite_schema WHERE type = 'table'",
                [],
                |row| row.get(0),
            )
            .unwrap()
    }

    #[test]
    fn one_daemon_owns_a_state_directory() {
        let temp = tempfile::tempdir().unwrap();
        let owner = acquire(temp.path()).unwrap();
        assert!(acquire(temp.path()).is_err());
        drop(owner);
        // A sibling test that spawns a process holds a copy of the lock's
        // descriptor from its fork until its exec, so the release can lag.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while let Err(error) = acquire(temp.path()) {
            assert!(std::time::Instant::now() < deadline, "{error}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn connections_share_one_schema_and_keep_their_own_durability() {
        let temp = tempfile::tempdir().unwrap();
        let synced = connect(temp.path(), Durability::Synced).unwrap();
        let buffered = connect(temp.path(), Durability::Buffered).unwrap();
        let level = |connection: &Connection| -> i64 {
            connection
                .pragma_query_value(None, "synchronous", |row| row.get(0))
                .unwrap()
        };
        assert_eq!((level(&synced), level(&buffered)), (2, 1));
        synced
            .execute("INSERT INTO processes(id, spawn) VALUES ('a', '{}')", [])
            .unwrap();
        let seen: i64 = buffered
            .query_row("SELECT COUNT(*) FROM processes", [], |row| row.get(0))
            .unwrap();
        assert_eq!(seen, 1);
    }

    #[test]
    fn a_database_of_the_version_before_loses_only_what_is_retired() {
        let temp = tempfile::tempdir().unwrap();
        let retired = RETIRED_DIRECTORIES.map(|name| temp.path().join(name));
        for directory in &retired {
            std::fs::create_dir(directory).unwrap();
            std::fs::write(directory.join("old"), "content").unwrap();
        }
        let expected = {
            let connection = connect(temp.path(), Durability::Synced).unwrap();
            let expected = tables(&connection);
            connection
                .execute_batch(
                    "INSERT INTO processes(id, spawn) VALUES ('kept', '{}');
                     CREATE TABLE jobs (id TEXT PRIMARY KEY, record TEXT NOT NULL) WITHOUT ROWID;
                     INSERT INTO jobs(id, record) VALUES ('old', '{}');
                     CREATE TABLE transfers (id TEXT PRIMARY KEY, record TEXT NOT NULL) WITHOUT ROWID;
                     CREATE TABLE transfer_inventory (
                         id TEXT NOT NULL REFERENCES transfers(id) ON DELETE CASCADE,
                         position INTEGER NOT NULL, PRIMARY KEY(id, position)
                     ) WITHOUT ROWID;
                     CREATE TABLE transfer_quarantine (id TEXT NOT NULL);
                     INSERT INTO transfers(id, record) VALUES ('old', '{}');
                     INSERT INTO transfer_inventory(id, position) VALUES ('old', 0);
                     PRAGMA user_version = 2;",
                )
                .unwrap();
            expected
        };
        let _owner = acquire(temp.path()).unwrap();
        let connection = connect(temp.path(), Durability::Synced).unwrap();
        assert_eq!(schema_version(&connection).unwrap(), SCHEMA_VERSION);
        assert_eq!(tables(&connection), expected);
        let kept: String = connection
            .query_row("SELECT id FROM processes", [], |row| row.get(0))
            .unwrap();
        assert_eq!(kept, "kept");
        assert!(retired.iter().all(|directory| !directory.exists()));
    }

    #[test]
    fn a_database_of_another_schema_is_moved_aside() {
        let temp = tempfile::tempdir().unwrap();
        {
            let connection = connect(temp.path(), Durability::Synced).unwrap();
            connection
                .execute("INSERT INTO processes(id, spawn) VALUES ('old', '{}')", [])
                .unwrap();
            connection
                .pragma_update(None, "user_version", SCHEMA_VERSION + 1)
                .unwrap();
        }
        assert!(matches!(
            connect(temp.path(), Durability::Synced),
            Err(StateDbError::Schema { found }) if found == SCHEMA_VERSION + 1
        ));
        let _owner = acquire(temp.path()).unwrap();
        let connection = connect(temp.path(), Durability::Synced).unwrap();
        let processes: i64 = connection
            .query_row("SELECT COUNT(*) FROM processes", [], |row| row.get(0))
            .unwrap();
        assert_eq!(processes, 0);
        assert!(tables(&connection) > 0);
        let aside = std::fs::read_dir(temp.path())
            .unwrap()
            .flatten()
            .filter(|entry| {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                name.starts_with("envd.sqlite3.unusable-")
                    && !name.ends_with("-wal")
                    && !name.ends_with("-shm")
            })
            .count();
        assert_eq!(aside, 1);
    }

    #[test]
    fn copies_moved_aside_are_deleted_once_old() {
        let temp = tempfile::tempdir().unwrap();
        let old = now_ms() - ANOMALY_RETENTION.as_millis() - 1;
        let recent = now_ms() - 1_000;
        let names = |stamp: u128| {
            ["", "-wal", "-shm"].map(|suffix| format!("{DATABASE}{ASIDE_MARK}{stamp}{suffix}"))
        };
        for name in names(old).iter().chain(&names(recent)) {
            std::fs::write(temp.path().join(name), b"copy").unwrap();
        }
        std::fs::write(temp.path().join("daemon-key"), b"key").unwrap();
        let _owner = acquire(temp.path()).unwrap();
        for name in names(old) {
            assert!(!temp.path().join(&name).exists(), "{name}");
        }
        for name in names(recent) {
            assert!(temp.path().join(&name).exists(), "{name}");
        }
        assert!(temp.path().join("daemon-key").exists());
    }

    #[test]
    fn a_file_sqlite_cannot_read_is_moved_aside() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join(DATABASE), vec![0x5a; 8192]).unwrap();
        let _owner = acquire(temp.path()).unwrap();
        assert!(connect(temp.path(), Durability::Synced).is_ok());
    }
}
