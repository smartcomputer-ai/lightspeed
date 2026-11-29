//! Transactional instance, input receipt and stdout journal storage. A single
//! daemon owns this database. Each operation runs off the Tokio runtime and
//! returns only after SQLite commits its effects.
mod journal;

use std::{
    fs::{File, OpenOptions},
    path::Path,
    sync::Arc,
};

use environment_protocol::{
    data::agent::{
        AgentInstanceState, AgentLimits, AgentSendOutcome, SendAgentParams, StartAgentParams,
    },
    error::{NotFoundReason, PreconditionReason, ProtocolError},
    ids::{AgentInstanceId, AgentOperationId},
};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use sha2::{Digest, Sha256};
use thiserror::Error;
use tokio::sync::Mutex;

use crate::{exec::spawn_record::SpawnRecord, process_group};

const DATABASE: &str = "journal.sqlite3";

#[derive(Clone)]
pub(super) struct AgentStore(Arc<Mutex<Inner>>);

struct Inner {
    connection: Connection,
    limits: AgentLimits,
    // Keep the lock until the SQLite connection closes.
    _owner: File,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum StartReservation {
    New,
    Existing(AgentInstanceState),
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum SendReservation {
    New,
    Pending,
    Recorded(AgentSendOutcome),
}

#[derive(Debug, Error)]
enum StoreError {
    #[error(transparent)]
    Sql(#[from] rusqlite::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Protocol(#[from] ProtocolError),
    #[error("invalid agent journal: {0}")]
    Invalid(&'static str),
}

impl StoreError {
    fn into_protocol(self) -> ProtocolError {
        match self {
            Self::Protocol(error) => error,
            other => ProtocolError::internal(format!("agent store: {other}")),
        }
    }
}

impl AgentStore {
    pub(super) fn exists(dir: &Path) -> bool {
        dir.join(DATABASE).exists()
    }

    pub(super) fn open(dir: &Path, limits: AgentLimits) -> anyhow::Result<Self> {
        std::fs::create_dir_all(dir)?;
        let owner = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.join("owner.lock"))?;
        owner
            .try_lock()
            .map_err(|error| anyhow::anyhow!("cannot acquire agent journal lock: {error}"))?;
        let mut connection = Connection::open(dir.join(DATABASE))?;
        connection.execute_batch("
            PRAGMA journal_mode = WAL;
            PRAGMA synchronous = FULL;
            PRAGMA foreign_keys = ON;
            CREATE TABLE IF NOT EXISTS instances (
                id TEXT PRIMARY KEY, request TEXT NOT NULL, state TEXT NOT NULL,
                live INTEGER NOT NULL, spawn TEXT,
                head INTEGER NOT NULL DEFAULT 0, ack INTEGER NOT NULL DEFAULT 0,
                backlog INTEGER NOT NULL DEFAULT 0 CHECK(backlog >= 0),
                stderr_end INTEGER NOT NULL DEFAULT 0,
                terminal_ms INTEGER, drained INTEGER NOT NULL DEFAULT 0,
                CHECK((live = 1) = (terminal_ms IS NULL))
            );
            CREATE INDEX IF NOT EXISTS live_instances ON instances(id) WHERE live = 1;
            CREATE INDEX IF NOT EXISTS ended_instances ON instances(terminal_ms) WHERE live = 0;
            CREATE TABLE IF NOT EXISTS messages (
                id TEXT NOT NULL REFERENCES instances(id), seq INTEGER NOT NULL, body BLOB NOT NULL,
                received_ms INTEGER NOT NULL, PRIMARY KEY(id, seq)
            ) WITHOUT ROWID;
            CREATE TABLE IF NOT EXISTS sends (
                id TEXT NOT NULL REFERENCES instances(id), operation TEXT NOT NULL,
                fingerprint BLOB NOT NULL, outcome TEXT CHECK(outcome IN ('written','unknown')),
                PRIMARY KEY(id, operation)
            ) WITHOUT ROWID;
            CREATE INDEX IF NOT EXISTS pending_sends ON sends(id) WHERE outcome IS NULL;
            CREATE TABLE IF NOT EXISTS diagnostics (
                id TEXT NOT NULL REFERENCES instances(id), end_offset INTEGER NOT NULL, body BLOB NOT NULL,
                PRIMARY KEY(id, end_offset)
            ) WITHOUT ROWID;
            CREATE TABLE IF NOT EXISTS expired (id TEXT PRIMARY KEY) WITHOUT ROWID;
        ")?;
        Self::recover(&mut connection)?;
        {
            let tx = connection.transaction()?;
            expire(&tx, now_ms(), limits.record_retention_ms)?;
            tx.commit()?;
        }
        let largest: Option<u64> =
            connection.query_row("SELECT MAX(length(body)) FROM messages", [], |row| {
                row.get(0)
            })?;
        if let Some(size) = largest
            && size > limits.max_message_bytes
        {
            anyhow::bail!(
                "agent journal has a retained {size}-byte message; raise maxMessageBytes to at least {size} and acknowledge the message before lowering it"
            );
        }
        Ok(Self(Arc::new(Mutex::new(Inner {
            connection,
            limits,
            _owner: owner,
        }))))
    }

    fn recover(connection: &mut Connection) -> Result<(), StoreError> {
        let tx = connection.transaction()?;
        {
            let boot = process_group::boot_id();
            let mut stmt =
                tx.prepare("SELECT spawn FROM instances WHERE live = 1 AND spawn IS NOT NULL")?;
            for spawn in stmt.query_map([], |row| row.get::<_, String>(0))? {
                let record: SpawnRecord = serde_json::from_str(&spawn?)?;
                if record.same_boot(boot.as_deref()) {
                    record.group().signal(process_group::GroupSignal::Kill);
                }
            }
        }
        tx.execute(
            "UPDATE instances SET state = ?1, live = 0, spawn = NULL, terminal_ms = ?2
             WHERE live = 1",
            params![
                serde_json::to_string(&AgentInstanceState::Interrupted {})?,
                now_ms()
            ],
        )?;
        tx.execute(
            "UPDATE sends SET outcome = 'unknown' WHERE outcome IS NULL",
            [],
        )?;
        tx.commit()?;
        Ok(())
    }

    async fn transaction<T, F>(&self, operation: F) -> Result<T, ProtocolError>
    where
        T: Send + 'static,
        F: FnOnce(&Transaction<'_>, &AgentLimits) -> Result<T, StoreError> + Send + 'static,
    {
        // Queue on the async side so competing requests never occupy blocking
        // workers merely waiting for this connection.
        let mut inner = Arc::clone(&self.0).lock_owned().await;
        tokio::task::spawn_blocking(move || {
            let Inner {
                connection, limits, ..
            } = &mut *inner;
            let tx = connection.transaction()?;
            let value = operation(&tx, limits)?;
            tx.commit()?;
            Ok::<_, StoreError>(value)
        })
        .await
        .map_err(|error| ProtocolError::internal(format!("agent store worker: {error}")))?
        .map_err(StoreError::into_protocol)
    }

    pub(super) async fn reserve_start(
        &self,
        params: &StartAgentParams,
        configured: bool,
    ) -> Result<StartReservation, ProtocolError> {
        let params = params.clone();
        self.transaction(move |tx, _| {
            let record = tx
                .query_row(
                    "SELECT request, state FROM instances WHERE id = ?1",
                    [params.instance_id.as_str()],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
                )
                .optional()?;
            if let Some((previous, state)) = record {
                if serde_json::from_str::<StartAgentParams>(&previous)? != params {
                    return Err(ProtocolError::failed_precondition(
                        PreconditionReason::AgentInstanceIdInUse,
                        "instance ID reserved with different parameters",
                    )
                    .into());
                }
                return Ok(StartReservation::Existing(serde_json::from_str(&state)?));
            }
            if is_expired(tx, &params.instance_id)? {
                return Err(expired_instance(&params.instance_id).into());
            }
            if !configured {
                return Err(ProtocolError::not_found_because(
                    NotFoundReason::UnknownAgent,
                    format!("unconfigured agent {}", params.agent_id),
                )
                .into());
            }
            tx.execute(
                "INSERT INTO instances(id, request, state, live) VALUES (?1, ?2, ?3, 1)",
                params![
                    params.instance_id.as_str(),
                    serde_json::to_string(&params)?,
                    serde_json::to_string(&AgentInstanceState::Starting {})?
                ],
            )?;
            Ok(StartReservation::New)
        })
        .await
    }

    pub(super) async fn record_group(
        &self,
        id: &AgentInstanceId,
        spawn: SpawnRecord,
    ) -> Result<(), ProtocolError> {
        let id = id.clone();
        self.transaction(move |tx, _| {
            let changed = tx.execute(
                "UPDATE instances SET spawn = ?2 WHERE id = ?1 AND live = 1",
                params![id.as_str(), serde_json::to_string(&spawn)?],
            )?;
            if changed != 1 {
                return Err(StoreError::Invalid("missing live spawn reservation"));
            }
            Ok(())
        })
        .await
    }

    pub(super) async fn state(
        &self,
        id: &AgentInstanceId,
    ) -> Result<AgentInstanceState, ProtocolError> {
        let id = id.clone();
        self.transaction(move |tx, _| state(tx, &id)).await
    }

    pub(super) async fn set_state(
        &self,
        id: &AgentInstanceId,
        new_state: AgentInstanceState,
    ) -> Result<(), ProtocolError> {
        let id = id.clone();
        self.transaction(move |tx, _| {
            let previous = state(tx, &id)?;
            if previous == new_state {
                return Ok(());
            }
            let live = is_live(&new_state);
            let forward = match new_state {
                AgentInstanceState::Starting {} => false,
                AgentInstanceState::Running {} => {
                    matches!(previous, AgentInstanceState::Starting {})
                }
                _ => is_live(&previous),
            };
            if !forward {
                return Err(StoreError::Invalid("invalid instance state transition"));
            }
            tx.execute(
                "UPDATE instances SET state = ?2, live = ?3,
                 spawn = CASE WHEN ?3 THEN spawn ELSE NULL END,
                 terminal_ms = CASE WHEN ?3 THEN NULL ELSE ?4 END WHERE id = ?1",
                params![
                    id.as_str(),
                    serde_json::to_string(&new_state)?,
                    live,
                    now_ms()
                ],
            )?;
            Ok(())
        })
        .await
    }

    /// Release terminal, fully consumed instances past the record retention
    /// at `now_ms`, leaving a tombstone for each. Returns how many expired.
    pub(super) async fn expire(&self, now_ms: i64) -> Result<usize, ProtocolError> {
        self.transaction(move |tx, limits| expire(tx, now_ms, limits.record_retention_ms))
            .await
    }

    pub(super) async fn reserve_send(
        &self,
        params: &SendAgentParams,
        input_open: bool,
    ) -> Result<SendReservation, ProtocolError> {
        let id = params.instance_id.clone();
        let operation = params.operation_id.clone();
        let data = params.data.clone();
        self.transaction(move |tx, limits| {
            let digest = Sha256::digest(data.as_bytes());
            let previous = tx
                .query_row(
                    "SELECT fingerprint, outcome FROM sends WHERE id = ?1 AND operation = ?2",
                    params![id.as_str(), operation.as_str()],
                    |row| Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, Option<String>>(1)?)),
                )
                .optional()?;
            if let Some((fingerprint, outcome)) = previous {
                if digest.as_slice() != fingerprint.as_slice() {
                    return Err(ProtocolError::failed_precondition(
                        PreconditionReason::OperationIdInUse,
                        "operation ID reserved for different input",
                    )
                    .into());
                }
                return match outcome.as_deref() {
                    None => Ok(SendReservation::Pending),
                    Some("written") => Ok(SendReservation::Recorded(AgentSendOutcome::Written)),
                    Some("unknown") => Ok(SendReservation::Recorded(AgentSendOutcome::Unknown)),
                    Some(_) => Err(StoreError::Invalid("unrecognized send outcome")),
                };
            }
            let len = data.as_bytes().len() as u64;
            if len > limits.max_message_bytes {
                return Err(
                    ProtocolError::above_ceiling("data", len, limits.max_message_bytes).into(),
                );
            }
            if !matches!(state(tx, &id)?, AgentInstanceState::Running {}) || !input_open {
                return Err(ProtocolError::failed_precondition(
                    PreconditionReason::InputClosed,
                    "instance stdin is closed",
                )
                .into());
            }
            tx.execute(
                "INSERT INTO sends(id, operation, fingerprint) VALUES (?1, ?2, ?3)",
                params![id.as_str(), operation.as_str(), digest.as_slice()],
            )?;
            Ok(SendReservation::New)
        })
        .await
    }

    pub(super) async fn finish_send(
        &self,
        id: &AgentInstanceId,
        operation: &AgentOperationId,
        outcome: AgentSendOutcome,
    ) -> Result<(), ProtocolError> {
        let id = id.clone();
        let operation = operation.clone();
        self.transaction(move |tx, _| {
            let outcome = match outcome {
                AgentSendOutcome::Written => "written",
                AgentSendOutcome::Unknown => "unknown",
            };
            let changed = tx.execute(
                "UPDATE sends SET outcome = ?3 WHERE id = ?1 AND operation = ?2
                 AND (outcome IS NULL OR outcome = ?3)",
                params![id.as_str(), operation.as_str(), outcome],
            )?;
            if changed != 1 {
                return Err(StoreError::Invalid("missing or conflicting send receipt"));
            }
            Ok(())
        })
        .await
    }
}

fn state(tx: &Transaction<'_>, id: &AgentInstanceId) -> Result<AgentInstanceState, StoreError> {
    let stored: Option<String> = tx
        .query_row(
            "SELECT state FROM instances WHERE id = ?1",
            [id.as_str()],
            |row| row.get(0),
        )
        .optional()?;
    match stored {
        Some(stored) => Ok(serde_json::from_str(&stored)?),
        None => Err(missing_instance(tx, id)),
    }
}

/// The error for an ID without an instance row: expired if a tombstone
/// remembers it, otherwise unknown.
fn missing_instance(tx: &Transaction<'_>, id: &AgentInstanceId) -> StoreError {
    match is_expired(tx, id) {
        Ok(true) => expired_instance(id).into(),
        Ok(false) => unknown_instance(id).into(),
        Err(error) => error,
    }
}

fn is_expired(tx: &Transaction<'_>, id: &AgentInstanceId) -> Result<bool, StoreError> {
    Ok(tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM expired WHERE id = ?1)",
        [id.as_str()],
        |row| row.get(0),
    )?)
}

fn unknown_instance(id: &AgentInstanceId) -> ProtocolError {
    ProtocolError::not_found(format!("unknown agent instance {id}"))
}

fn expired_instance(id: &AgentInstanceId) -> ProtocolError {
    ProtocolError::not_found_because(
        NotFoundReason::Expired,
        format!("agent instance {id} expired"),
    )
}

/// Deletes each expired instance with its journal, receipts and diagnostics
/// in the caller's transaction. A journal never consumed to its end keeps
/// its instance.
fn expire(tx: &Transaction<'_>, now_ms: i64, retention_ms: u64) -> Result<usize, StoreError> {
    let cutoff = now_ms.saturating_sub(i64::try_from(retention_ms).unwrap_or(i64::MAX));
    let ids = tx
        .prepare(
            "SELECT id FROM instances WHERE live = 0 AND terminal_ms <= ?1
             AND (ack = head OR drained = 1)",
        )?
        .query_map([cutoff], |row| row.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    for id in &ids {
        for statement in [
            "DELETE FROM messages WHERE id = ?1",
            "DELETE FROM sends WHERE id = ?1",
            "DELETE FROM diagnostics WHERE id = ?1",
            "DELETE FROM instances WHERE id = ?1",
            "INSERT INTO expired(id) VALUES (?1)",
        ] {
            tx.prepare_cached(statement)?.execute([id])?;
        }
    }
    Ok(ids.len())
}

/// Wall-clock milliseconds, the clock of the record retention. A clock that
/// jumps forward expires records early, like the job record retention.
pub(super) fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
        })
}

fn is_live(state: &AgentInstanceState) -> bool {
    matches!(
        state,
        AgentInstanceState::Starting {}
            | AgentInstanceState::Running {}
            | AgentInstanceState::Stopping {}
    )
}

#[cfg(test)]
mod tests;
