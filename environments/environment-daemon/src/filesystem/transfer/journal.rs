//! Durable transfer records in the daemon's record database.
//!
//! An operation is recorded at begin, before its staging directory exists,
//! so a restart can discard its staging directory and spool; when its commit
//! starts; and when it finishes, as its receipt. A receipt keeps the staging
//! and spool records until a sweep confirmed their removal. A completed
//! capture also keeps its sealed inventory with its receipt, so a retried
//! capture can page it again; removing the receipt removes the inventory.
//! Every write is on disk when it returns.
//!
//! The record tags its native path encoding. Foreign encodings and
//! undecodable records are moved to a quarantine table instead of
//! interpreted for cleanup, which frees their operation id. A quarantined
//! record is deleted once it is older than the anomaly retention.

use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard},
};

use environment_protocol::{
    data::transfer::{BeginTransferParams, InventoryEntry, TransferStatus},
    error::ProtocolError,
    ids::TransferOperationId,
};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
#[cfg(unix)]
use std::os::unix::ffi::{OsStrExt, OsStringExt};
#[cfg(windows)]
use std::os::windows::ffi::{OsStrExt, OsStringExt};

use crate::state_db::{self, ANOMALY_RETENTION, Durability};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Record {
    pub format: JournalFormat,
    pub params: BeginTransferParams,
    pub status: TransferStatus,
    /// The staging entry of an active publish.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage: Option<StageRecord>,
    /// The upload spool of an active publish.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spool: Option<PathBuf>,
    /// A publish's commit started: after a restart, whether it published
    /// is unknown.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub committing: bool,
}

/// How a record's native paths are encoded. A record of the other
/// convention is never interpreted for cleanup.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) enum JournalFormat {
    PosixBytes,
    WindowsUtf16Le,
}
impl JournalFormat {
    pub fn native() -> Self {
        if cfg!(windows) {
            Self::WindowsUtf16Le
        } else {
            Self::PosixBytes
        }
    }
}

/// Where staging lives: the canonical segments of its parent
/// below the filesystem root (Unix bytes or Windows UTF-16LE) and its
/// name.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct StageRecord {
    pub parent: Vec<Vec<u8>>,
    pub name: String,
}

impl StageRecord {
    pub fn new(parent: &[OsString], name: &str) -> Self {
        Self {
            parent: parent
                .iter()
                .map(|segment| {
                    #[cfg(unix)]
                    {
                        segment.as_bytes().to_vec()
                    }
                    #[cfg(windows)]
                    {
                        segment.encode_wide().flat_map(u16::to_le_bytes).collect()
                    }
                })
                .collect(),
            name: name.to_owned(),
        }
    }

    pub fn parent_segments(&self) -> Option<Vec<OsString>> {
        self.parent
            .iter()
            .map(|segment| {
                #[cfg(unix)]
                let value = OsString::from_vec(segment.clone());
                #[cfg(windows)]
                let value = {
                    if !segment.len().is_multiple_of(2) {
                        return None;
                    }
                    OsString::from_wide(
                        &segment
                            .as_chunks::<2>()
                            .0
                            .iter()
                            .map(|pair| u16::from_le_bytes(*pair))
                            .collect::<Vec<_>>(),
                    )
                };
                let path = Path::new(&value);
                let mut components = path.components();
                matches!(components.next(), Some(std::path::Component::Normal(_))).then_some(())?;
                if components.next().is_some() {
                    return None;
                }
                Some(value)
            })
            .collect()
    }
}

pub(super) fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or_default()
}

fn store_error(error: impl std::fmt::Display) -> ProtocolError {
    ProtocolError::internal(format!("transfer journal: {error}"))
}

/// The transfer records of one daemon.
pub(super) struct Journal {
    connection: Mutex<Connection>,
}

impl Journal {
    pub fn open(state_dir: &Path) -> Result<Self, ProtocolError> {
        let connection = state_db::connect(state_dir, Durability::Synced).map_err(store_error)?;
        Ok(Self {
            connection: Mutex::new(connection),
        })
    }

    fn connection(&self) -> MutexGuard<'_, Connection> {
        self.connection
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Write a record, keeping any inventory retained with it.
    pub fn write(&self, id: &TransferOperationId, record: &Record) -> Result<(), ProtocolError> {
        let encoded = serde_json::to_string(record)
            .map_err(|error| ProtocolError::internal(format!("encode transfer record: {error}")))?;
        self.connection()
            .execute(
                "INSERT INTO transfers(id, record) VALUES (?1, ?2)
                 ON CONFLICT(id) DO UPDATE SET record = excluded.record",
                params![id.as_str(), encoded],
            )
            .map_err(store_error)?;
        Ok(())
    }

    /// Read a record; `Ok(None)` when there is none or it was quarantined.
    pub fn read(&self, id: &TransferOperationId) -> Result<Option<Record>, ProtocolError> {
        let mut connection = self.connection();
        let stored: Option<String> = connection
            .query_row(
                "SELECT record FROM transfers WHERE id = ?1",
                [id.as_str()],
                |row| row.get(0),
            )
            .optional()
            .map_err(store_error)?;
        let Some(stored) = stored else {
            return Ok(None);
        };
        match decode(&stored) {
            Ok(record) => Ok(Some(record)),
            Err(reason) => {
                quarantine(&mut connection, id.as_str(), &reason);
                Ok(None)
            }
        }
    }

    /// Every readable record with its id, in no particular order.
    pub fn all(&self) -> Vec<(TransferOperationId, Record)> {
        let mut connection = self.connection();
        let stored: rusqlite::Result<Vec<(String, String)>> = connection
            .prepare("SELECT id, record FROM transfers")
            .and_then(|mut statement| {
                statement
                    .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
                    .collect()
            });
        let stored = match stored {
            Ok(stored) => stored,
            Err(error) => {
                eprintln!("lightspeed-envd: reading the transfer journal: {error}");
                return Vec::new();
            }
        };
        let mut records = Vec::new();
        for (id, stored) in stored {
            let decoded = decode(&stored).and_then(|record| {
                TransferOperationId::new(&id)
                    .map(|id| (id, record))
                    .map_err(|error| error.to_string())
            });
            match decoded {
                Ok(entry) => records.push(entry),
                Err(reason) => quarantine(&mut connection, &id, &reason),
            }
        }
        records
    }

    /// Remove a record and any inventory retained with it.
    pub fn remove(&self, id: &TransferOperationId) {
        if let Err(error) = self
            .connection()
            .execute("DELETE FROM transfers WHERE id = ?1", [id.as_str()])
        {
            eprintln!("lightspeed-envd: removing the record of transfer {id}: {error}");
        }
    }

    /// Retain a completed capture's inventory with its record, before its
    /// receipt.
    pub fn write_inventory(
        &self,
        id: &TransferOperationId,
        entries: &[InventoryEntry],
    ) -> Result<(), ProtocolError> {
        let mut connection = self.connection();
        let tx = connection.transaction().map_err(store_error)?;
        tx.execute(
            "DELETE FROM transfer_inventory WHERE id = ?1",
            [id.as_str()],
        )
        .map_err(store_error)?;
        {
            let mut insert = tx
                .prepare("INSERT INTO transfer_inventory(id, position, entry) VALUES (?1, ?2, ?3)")
                .map_err(store_error)?;
            for (position, entry) in entries.iter().enumerate() {
                let encoded = serde_json::to_string(entry).map_err(|error| {
                    ProtocolError::internal(format!("encode transfer inventory: {error}"))
                })?;
                insert
                    .execute(params![id.as_str(), position as i64, encoded])
                    .map_err(store_error)?;
            }
        }
        let recorded = tx
            .execute(
                "UPDATE transfers SET has_inventory = 1 WHERE id = ?1",
                [id.as_str()],
            )
            .map_err(store_error)?;
        if recorded != 1 {
            return Err(store_error(format!("transfer {id} has no record")));
        }
        tx.commit().map_err(store_error)
    }

    /// Up to `limit` entries of a retained inventory from `index`, and
    /// whether more follow; `Ok(None)` when none is retained.
    pub fn read_inventory(
        &self,
        id: &TransferOperationId,
        index: usize,
        limit: usize,
    ) -> Result<Option<(Vec<InventoryEntry>, bool)>, ProtocolError> {
        let connection = self.connection();
        let retained: Option<bool> = connection
            .query_row(
                "SELECT has_inventory FROM transfers WHERE id = ?1",
                [id.as_str()],
                |row| row.get(0),
            )
            .optional()
            .map_err(store_error)?;
        if retained != Some(true) {
            return Ok(None);
        }
        let mut statement = connection
            .prepare(
                "SELECT entry FROM transfer_inventory WHERE id = ?1 AND position >= ?2
                 ORDER BY position LIMIT ?3",
            )
            .map_err(store_error)?;
        // One more than asked for tells whether more follow.
        let fetch = i64::try_from(limit).map_or(i64::MAX, |limit| limit.saturating_add(1));
        let stored: Vec<String> = statement
            .query_map(
                params![id.as_str(), i64::try_from(index).unwrap_or(i64::MAX), fetch],
                |row| row.get(0),
            )
            .and_then(Iterator::collect)
            .map_err(store_error)?;
        let more = stored.len() > limit;
        let entries = stored
            .iter()
            .take(limit)
            .map(|entry| {
                serde_json::from_str(entry).map_err(|error| {
                    ProtocolError::internal(format!("decode transfer inventory: {error}"))
                })
            })
            .collect::<Result<_, _>>()?;
        Ok(Some((entries, more)))
    }
}

#[cfg(test)]
impl Journal {
    /// Ids of quarantined records, oldest first.
    pub fn quarantined(&self) -> Vec<String> {
        let connection = self.connection();
        let mut statement = connection
            .prepare("SELECT id FROM transfer_quarantine ORDER BY rowid")
            .unwrap();
        statement
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }
}

fn decode(stored: &str) -> Result<Record, String> {
    match serde_json::from_str::<Record>(stored) {
        Ok(record) if record.format == JournalFormat::native() => Ok(record),
        Ok(_) => Err("journal path convention differs from this daemon".to_owned()),
        Err(error) => Err(error.to_string()),
    }
}

/// Move a record this daemon cannot interpret out of the journal, and
/// drop quarantined records past their retention.
fn quarantine(connection: &mut Connection, id: &str, reason: &str) {
    eprintln!("lightspeed-envd: unreadable record of transfer {id} quarantined: {reason}");
    let retention = i64::try_from(ANOMALY_RETENTION.as_millis()).unwrap_or(i64::MAX);
    let moved = connection.transaction().and_then(|tx| {
        tx.execute(
            "DELETE FROM transfer_quarantine WHERE quarantined_ms <= ?1",
            [now_ms().saturating_sub(retention)],
        )?;
        tx.execute(
            "INSERT INTO transfer_quarantine(id, record, reason, quarantined_ms)
             SELECT id, record, ?2, ?3 FROM transfers WHERE id = ?1",
            params![id, reason, now_ms()],
        )?;
        tx.execute("DELETE FROM transfers WHERE id = ?1", [id])?;
        tx.commit()
    });
    if let Err(error) = moved {
        eprintln!("lightspeed-envd: quarantining the record of transfer {id}: {error}");
    }
}
