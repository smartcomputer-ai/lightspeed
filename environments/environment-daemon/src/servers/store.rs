//! Transactional instance, input receipt and stdout journal storage in the
//! daemon's record database. Each operation runs off the Tokio runtime and
//! returns only after SQLite commits its effects to disk.
mod journal;

use std::{path::Path, sync::Arc};

use environment_protocol::{
    data::server::{
        JournalRelease, KeyedServerInstance, SendServerParams, ServerInstanceSelection,
        ServerInstanceState, ServerLimits, ServerSendOutcome, StartServerParams,
    },
    error::{NotFoundReason, PreconditionReason, ProtocolError},
    ids::{ServerInstanceId, ServerOperationId},
};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use sha2::{Digest, Sha256};
use thiserror::Error;
use tokio::sync::Mutex;

use crate::state_db::{self, Durability};
#[cfg(not(windows))]
use crate::{exec::spawn_record::SpawnRecord, process_group};

#[derive(Clone)]
pub(super) struct ServerStore(Arc<Mutex<Inner>>);

struct Inner {
    connection: Connection,
    limits: ServerLimits,
}

/// The instance a start addressed, with what its supervisor needs to know.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Reserved {
    pub id: ServerInstanceId,
    /// Present for a keyed start.
    pub keyed: Option<KeyedServerInstance>,
    /// The idle window of a keyed instance, in place of the read lease.
    pub idle_stop_ms: Option<u64>,
    pub release: JournalRelease,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum StartReservation {
    New(Reserved),
    Existing(Reserved, ServerInstanceState),
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum SendReservation {
    New {
        written_after: u64,
    },
    Pending {
        written_after: u64,
    },
    Recorded {
        outcome: ServerSendOutcome,
        written_after: u64,
        /// The other generation of the key that holds the receipt.
        recorded_on: Option<ServerInstanceId>,
    },
}

#[derive(Debug, Error)]
enum StoreError {
    #[error(transparent)]
    Sql(#[from] rusqlite::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Protocol(#[from] ProtocolError),
    #[error("invalid server journal: {0}")]
    Invalid(&'static str),
}

impl StoreError {
    fn into_protocol(self) -> ProtocolError {
        match self {
            Self::Protocol(error) => error,
            other => ProtocolError::internal(format!("server store: {other}")),
        }
    }
}

impl ServerStore {
    /// An earlier daemon left instances or expired ids here.
    pub(super) fn has_records(state_dir: &Path) -> anyhow::Result<bool> {
        let connection = state_db::connect(state_dir, Durability::Buffered)?;
        Ok(connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM server_instances)
                 OR EXISTS(SELECT 1 FROM server_expired)
                 OR EXISTS(SELECT 1 FROM server_keys)",
            [],
            |row| row.get(0),
        )?)
    }

    pub(super) fn open(state_dir: &Path, limits: ServerLimits) -> anyhow::Result<Self> {
        let mut connection = state_db::connect(state_dir, Durability::Synced)?;
        Self::recover(&mut connection)?;
        {
            let tx = connection.transaction()?;
            expire(&tx, now_ms(), &limits)?;
            tx.commit()?;
        }
        let largest: Option<u64> =
            connection.query_row("SELECT MAX(length(body)) FROM server_messages", [], |row| {
                row.get(0)
            })?;
        if let Some(size) = largest
            && size > limits.max_message_bytes
        {
            anyhow::bail!(
                "server journal has a retained {size}-byte message; raise maxMessageBytes to at least {size} and acknowledge the message before lowering it"
            );
        }
        Ok(Self(Arc::new(Mutex::new(Inner { connection, limits }))))
    }

    fn recover(connection: &mut Connection) -> Result<(), StoreError> {
        let tx = connection.transaction()?;
        // Windows closes the non-inheritable Job Object with the old daemon.
        #[cfg(not(windows))]
        {
            let boot = process_group::boot_id();
            let mut stmt = tx.prepare(
                "SELECT spawn FROM server_instances WHERE live = 1 AND spawn IS NOT NULL",
            )?;
            for spawn in stmt.query_map([], |row| row.get::<_, String>(0))? {
                let record: SpawnRecord = serde_json::from_str(&spawn?)?;
                if record.same_boot(boot.as_deref()) {
                    record.group().signal(process_group::GroupSignal::Kill);
                }
            }
        }
        tx.execute(
            "UPDATE server_instances SET state = ?1, live = 0, spawn = NULL, terminal_ms = ?2
             WHERE live = 1",
            params![
                serde_json::to_string(&ServerInstanceState::Interrupted {})?,
                now_ms()
            ],
        )?;
        tx.execute(
            "UPDATE server_sends SET outcome = 'unknown' WHERE outcome IS NULL",
            [],
        )?;
        tx.commit()?;
        Ok(())
    }

    async fn transaction<T, F>(&self, operation: F) -> Result<T, ProtocolError>
    where
        T: Send + 'static,
        F: FnOnce(&Transaction<'_>, &ServerLimits) -> Result<T, StoreError> + Send + 'static,
    {
        // Queue on the async side so competing requests never occupy blocking
        // workers merely waiting for this connection.
        let mut inner = Arc::clone(&self.0).lock_owned().await;
        tokio::task::spawn_blocking(move || {
            let Inner { connection, limits } = &mut *inner;
            let tx = connection.transaction()?;
            let value = operation(&tx, limits)?;
            tx.commit()?;
            Ok::<_, StoreError>(value)
        })
        .await
        .map_err(|error| ProtocolError::internal(format!("server store worker: {error}")))?
        .map_err(StoreError::into_protocol)
    }

    /// Reserve the instance a start addresses. `now_ms` names a new keyed
    /// instance, so the caller's clock keeps its ids apart from expired ones.
    pub(super) async fn reserve_start(
        &self,
        params: &StartServerParams,
        configured: bool,
        now_ms: i64,
    ) -> Result<StartReservation, ProtocolError> {
        if !params.secret_env.is_empty() {
            return Err(ProtocolError::internal(
                "server reservation must omit launch secrets",
            ));
        }
        let params = params.clone();
        self.transaction(move |tx, limits| match &params.instance {
            ServerInstanceSelection::Id { instance_id } => {
                reserve_named(tx, &params, instance_id, configured)
            }
            ServerInstanceSelection::Key {
                key,
                start_id,
                idle_stop_ms,
                ..
            } => {
                if *idle_stop_ms == 0 {
                    return Err(ProtocolError::invalid_field(
                        "idleStopMs",
                        "idleStopMs must be positive",
                    )
                    .into());
                }
                if *idle_stop_ms > limits.max_idle_stop_ms {
                    return Err(ProtocolError::above_ceiling(
                        "idleStopMs",
                        *idle_stop_ms,
                        limits.max_idle_stop_ms,
                    )
                    .into());
                }
                reserve_keyed(
                    tx,
                    &params,
                    key.as_str(),
                    start_id,
                    *idle_stop_ms,
                    configured,
                    now_ms,
                )
            }
        })
        .await
    }

    #[cfg(not(windows))]
    pub(super) async fn record_group(
        &self,
        id: &ServerInstanceId,
        spawn: SpawnRecord,
    ) -> Result<(), ProtocolError> {
        let id = id.clone();
        self.transaction(move |tx, _| {
            let changed = tx.execute(
                "UPDATE server_instances SET spawn = ?2 WHERE id = ?1 AND live = 1",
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
        id: &ServerInstanceId,
    ) -> Result<ServerInstanceState, ProtocolError> {
        let id = id.clone();
        self.transaction(move |tx, _| state(tx, &id)).await
    }

    pub(super) async fn set_state(
        &self,
        id: &ServerInstanceId,
        new_state: ServerInstanceState,
    ) -> Result<(), ProtocolError> {
        let id = id.clone();
        self.transaction(move |tx, _| {
            let previous = state(tx, &id)?;
            if previous == new_state {
                return Ok(());
            }
            let live = is_live(&new_state);
            let forward = match new_state {
                ServerInstanceState::Starting {} => false,
                ServerInstanceState::Running {} => {
                    matches!(previous, ServerInstanceState::Starting {})
                }
                _ => is_live(&previous),
            };
            if !forward {
                return Err(StoreError::Invalid("invalid instance state transition"));
            }
            tx.execute(
                "UPDATE server_instances SET state = ?2, live = ?3,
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

    /// Release terminal instances past their retention at `now_ms`, leaving
    /// a tombstone for each. Returns how many expired.
    pub(super) async fn expire(&self, now_ms: i64) -> Result<usize, ProtocolError> {
        self.transaction(move |tx, limits| expire(tx, now_ms, limits))
            .await
    }

    pub(super) async fn reserve_send(
        &self,
        params: &SendServerParams,
        input_open: bool,
    ) -> Result<SendReservation, ProtocolError> {
        let id = params.instance_id.clone();
        let operation = params.operation_id.clone();
        let data = params.data.clone();
        self.transaction(move |tx, limits| {
            let digest = Sha256::digest(data.as_bytes());
            let previous = tx
                .query_row(
                    "SELECT fingerprint, outcome, head FROM server_sends
                     WHERE id = ?1 AND operation = ?2",
                    params![id.as_str(), operation.as_str()],
                    receipt,
                )
                .optional()?;
            if let Some((fingerprint, outcome, written_after)) = previous {
                check_fingerprint(&digest, &fingerprint)?;
                return match outcome {
                    None => Ok(SendReservation::Pending { written_after }),
                    Some(outcome) => Ok(SendReservation::Recorded {
                        outcome: outcome?,
                        written_after,
                        recorded_on: None,
                    }),
                };
            }
            // Operations of a keyed instance are scoped to its key: a receipt
            // on another generation answers the send, and nothing is written.
            let elsewhere = tx
                .query_row(
                    "SELECT s.fingerprint, s.outcome, s.head, s.id
                     FROM server_instances this
                     JOIN server_instances other ON other.scope = this.scope AND other.id != this.id
                     JOIN server_sends s ON s.id = other.id AND s.operation = ?2
                     WHERE this.id = ?1
                     ORDER BY other.generation DESC LIMIT 1",
                    params![id.as_str(), operation.as_str()],
                    |row| Ok((receipt(row)?, row.get::<_, String>(3)?)),
                )
                .optional()?;
            if let Some(((fingerprint, outcome, written_after), other)) = elsewhere {
                check_fingerprint(&digest, &fingerprint)?;
                return Ok(SendReservation::Recorded {
                    // Only a live writer leaves a receipt pending, and a key
                    // has no second live generation.
                    outcome: outcome.transpose()?.unwrap_or(ServerSendOutcome::Unknown),
                    written_after,
                    recorded_on: Some(
                        ServerInstanceId::new(other)
                            .map_err(|_| StoreError::Invalid("stored instance id"))?,
                    ),
                });
            }
            let len = data.as_bytes().len() as u64;
            if len > limits.max_message_bytes {
                return Err(
                    ProtocolError::above_ceiling("data", len, limits.max_message_bytes).into(),
                );
            }
            if !matches!(state(tx, &id)?, ServerInstanceState::Running {}) || !input_open {
                return Err(ProtocolError::failed_precondition(
                    PreconditionReason::InputClosed,
                    "instance stdin is closed",
                )
                .into());
            }
            let written_after: u64 = tx.query_row(
                "SELECT head FROM server_instances WHERE id = ?1",
                [id.as_str()],
                |row| row.get(0),
            )?;
            tx.execute(
                "INSERT INTO server_sends(id, operation, fingerprint, head)
                 VALUES (?1, ?2, ?3, ?4)",
                params![
                    id.as_str(),
                    operation.as_str(),
                    digest.as_slice(),
                    written_after
                ],
            )?;
            Ok(SendReservation::New { written_after })
        })
        .await
    }

    pub(super) async fn finish_send(
        &self,
        id: &ServerInstanceId,
        operation: &ServerOperationId,
        outcome: ServerSendOutcome,
    ) -> Result<(), ProtocolError> {
        let id = id.clone();
        let operation = operation.clone();
        self.transaction(move |tx, _| {
            let outcome = match outcome {
                ServerSendOutcome::Written => "written",
                ServerSendOutcome::Unknown => "unknown",
            };
            let changed = tx.execute(
                "UPDATE server_sends SET outcome = ?3 WHERE id = ?1 AND operation = ?2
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

type Receipt = (Vec<u8>, Option<Result<ServerSendOutcome, StoreError>>, u64);

fn receipt(row: &rusqlite::Row<'_>) -> rusqlite::Result<Receipt> {
    let outcome = row
        .get::<_, Option<String>>(1)?
        .map(|outcome| match outcome.as_str() {
            "written" => Ok(ServerSendOutcome::Written),
            "unknown" => Ok(ServerSendOutcome::Unknown),
            _ => Err(StoreError::Invalid("unrecognized send outcome")),
        });
    Ok((row.get(0)?, outcome, row.get(2)?))
}

fn check_fingerprint(digest: &[u8], recorded: &[u8]) -> Result<(), StoreError> {
    if digest != recorded {
        return Err(ProtocolError::failed_precondition(
            PreconditionReason::OperationIdInUse,
            "operation ID reserved for different input",
        )
        .into());
    }
    Ok(())
}

fn unconfigured(params: &StartServerParams) -> StoreError {
    ProtocolError::not_found_because(
        NotFoundReason::UnknownServer,
        format!("unconfigured {} server {}", params.driver, params.name),
    )
    .into()
}

fn insert_instance(
    tx: &Transaction<'_>,
    id: &ServerInstanceId,
    params: &StartServerParams,
    keyed: Option<(i64, &KeyedServerInstance, u64)>,
) -> Result<(), StoreError> {
    tx.execute(
        "INSERT INTO server_instances(
             id, request, state, live, timed, scope, generation, started_by, idle_stop_ms
         ) VALUES (?1, ?2, ?3, 1, ?4, ?5, ?6, ?7, ?8)",
        params![
            id.as_str(),
            serde_json::to_string(params)?,
            serde_json::to_string(&ServerInstanceState::Starting {})?,
            params.release == JournalRelease::Timed,
            keyed.map(|(scope, _, _)| scope),
            keyed.map(|(_, keyed, _)| keyed.generation),
            keyed.map(|(_, keyed, _)| keyed.started_by.as_str()),
            keyed.map(|(_, _, idle_stop_ms)| idle_stop_ms),
        ],
    )?;
    Ok(())
}

fn reserve_named(
    tx: &Transaction<'_>,
    params: &StartServerParams,
    id: &ServerInstanceId,
    configured: bool,
) -> Result<StartReservation, StoreError> {
    let reserved = Reserved {
        id: id.clone(),
        keyed: None,
        idle_stop_ms: None,
        release: params.release,
    };
    let record = tx
        .query_row(
            "SELECT request, state FROM server_instances WHERE id = ?1",
            [id.as_str()],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()?;
    if let Some((previous, state)) = record {
        if serde_json::from_str::<StartServerParams>(&previous)? != *params {
            return Err(ProtocolError::failed_precondition(
                PreconditionReason::ServerInstanceIdInUse,
                "instance ID reserved with different parameters",
            )
            .into());
        }
        return Ok(StartReservation::Existing(
            reserved,
            serde_json::from_str(&state)?,
        ));
    }
    if is_expired(tx, id)? {
        return Err(expired_instance(id).into());
    }
    if !configured {
        return Err(unconfigured(params));
    }
    insert_instance(tx, id, params, None)?;
    Ok(StartReservation::New(reserved))
}

/// The key's live instance, or its next generation. A generation that has
/// ended is never returned: its process and state are gone.
fn reserve_keyed(
    tx: &Transaction<'_>,
    params: &StartServerParams,
    key: &str,
    start_id: &ServerOperationId,
    idle_stop_ms: u64,
    configured: bool,
    now_ms: i64,
) -> Result<StartReservation, StoreError> {
    let scope = tx
        .query_row(
            "SELECT scope, generation, instance FROM server_keys
             WHERE driver = ?1 AND name = ?2 AND key = ?3",
            params![params.driver.as_str(), params.name.as_str(), key],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, u64>(1)?,
                    row.get::<_, String>(2)?,
                ))
            },
        )
        .optional()?;
    if let Some((_, generation, instance)) = &scope {
        let current = tx
            .query_row(
                "SELECT state, live, timed, started_by, idle_stop_ms
                 FROM server_instances WHERE id = ?1",
                [instance],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, bool>(1)?,
                        row.get::<_, bool>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, u64>(4)?,
                    ))
                },
            )
            .optional()?;
        if let Some((state, true, timed, started_by, idle_stop_ms)) = current {
            let release = if timed {
                JournalRelease::Timed
            } else {
                JournalRelease::Acknowledged
            };
            if release != params.release {
                return Err(ProtocolError::invalid_field(
                    "release",
                    "the key's live instance uses the other release mode",
                )
                .into());
            }
            let id = ServerInstanceId::new(instance.as_str())
                .map_err(|_| StoreError::Invalid("stored instance id"))?;
            return Ok(StartReservation::Existing(
                Reserved {
                    id: id.clone(),
                    keyed: Some(KeyedServerInstance {
                        instance_id: id,
                        generation: *generation,
                        started_by: ServerOperationId::new(started_by)
                            .map_err(|_| StoreError::Invalid("stored start id"))?,
                    }),
                    idle_stop_ms: Some(idle_stop_ms),
                    release,
                },
                serde_json::from_str(&state)?,
            ));
        }
    }
    if !configured {
        return Err(unconfigured(params));
    }
    // Check inside the same transaction as the live lookup, before reserving
    // an id or advancing the generation. A normal start rechecks for races.
    if matches!(
        params.instance,
        ServerInstanceSelection::Key {
            reuse_only: true,
            ..
        }
    ) {
        return Err(ProtocolError::not_found("no live server for this key").into());
    }
    let generation = scope
        .as_ref()
        .map_or(1, |(_, generation, _)| generation + 1);
    // The digest keeps the id inside the id grammar whatever the key holds.
    // The clock keeps it apart from the ids of a key whose row was forgotten.
    let digest = Sha256::digest(
        [params.driver.as_str(), params.name.as_str(), key]
            .join("\0")
            .as_bytes(),
    );
    let id = ServerInstanceId::new(format!(
        "keyed-{}-{generation}-{now_ms}",
        hex::encode(&digest[..8])
    ))
    .map_err(|_| StoreError::Invalid("derived instance id"))?;
    let scope = match scope {
        Some((scope, _, _)) => {
            tx.execute(
                "UPDATE server_keys SET generation = ?2, instance = ?3 WHERE scope = ?1",
                params![scope, generation, id.as_str()],
            )?;
            scope
        }
        None => {
            tx.execute(
                "INSERT INTO server_keys(driver, name, key, generation, instance)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    params.driver.as_str(),
                    params.name.as_str(),
                    key,
                    generation,
                    id.as_str()
                ],
            )?;
            tx.last_insert_rowid()
        }
    };
    let keyed = KeyedServerInstance {
        instance_id: id.clone(),
        generation,
        started_by: start_id.clone(),
    };
    insert_instance(tx, &id, params, Some((scope, &keyed, idle_stop_ms)))?;
    Ok(StartReservation::New(Reserved {
        id,
        keyed: Some(keyed),
        idle_stop_ms: Some(idle_stop_ms),
        release: params.release,
    }))
}

fn state(tx: &Transaction<'_>, id: &ServerInstanceId) -> Result<ServerInstanceState, StoreError> {
    let stored: Option<String> = tx
        .query_row(
            "SELECT state FROM server_instances WHERE id = ?1",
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
fn missing_instance(tx: &Transaction<'_>, id: &ServerInstanceId) -> StoreError {
    match is_expired(tx, id) {
        Ok(true) => expired_instance(id).into(),
        Ok(false) => unknown_instance(id).into(),
        Err(error) => error,
    }
}

fn is_expired(tx: &Transaction<'_>, id: &ServerInstanceId) -> Result<bool, StoreError> {
    Ok(tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM server_expired WHERE id = ?1)",
        [id.as_str()],
        |row| row.get(0),
    )?)
}

fn unknown_instance(id: &ServerInstanceId) -> ProtocolError {
    ProtocolError::not_found(format!("unknown server instance {id}"))
}

fn expired_instance(id: &ServerInstanceId) -> ProtocolError {
    ProtocolError::not_found_because(
        NotFoundReason::Expired,
        format!("server instance {id} expired"),
    )
}

/// A tombstone outlives its instance's record by this many record
/// retentions. After that the ID is unknown again.
const TOMBSTONE_RETENTIONS: u64 = 4;

/// Deletes each expired instance with its journal, receipts and diagnostics
/// in the caller's transaction, and forgets old tombstones. A consumed
/// journal expires after the record retention, one never consumed to its
/// end after the unread retention.
fn expire(tx: &Transaction<'_>, now_ms: i64, limits: &ServerLimits) -> Result<usize, StoreError> {
    let before =
        |retention_ms: u64| now_ms.saturating_sub(i64::try_from(retention_ms).unwrap_or(i64::MAX));
    let ids = tx
        .prepare(
            "SELECT id FROM server_instances WHERE live = 0 AND (
                 (terminal_ms <= ?1 AND (ack = head OR drained = 1)) OR terminal_ms <= ?2
             )",
        )?
        .query_map(
            [
                before(limits.record_retention_ms),
                before(limits.unread_retention_ms),
            ],
            |row| row.get::<_, String>(0),
        )?
        .collect::<Result<Vec<_>, _>>()?;
    for id in &ids {
        for statement in [
            "DELETE FROM server_messages WHERE id = ?1",
            "DELETE FROM server_sends WHERE id = ?1",
            "DELETE FROM server_diagnostics WHERE id = ?1",
            "DELETE FROM server_instances WHERE id = ?1",
        ] {
            tx.prepare_cached(statement)?.execute([id])?;
        }
        tx.prepare_cached("INSERT INTO server_expired(id, expired_ms) VALUES (?1, ?2)")?
            .execute(params![id, now_ms])?;
    }
    tx.execute(
        "DELETE FROM server_expired WHERE expired_ms <= ?1",
        [before(
            limits
                .record_retention_ms
                .saturating_mul(TOMBSTONE_RETENTIONS),
        )],
    )?;
    // A key is remembered as long as its last instance or that instance's
    // tombstone, so its generations keep counting until then.
    tx.execute(
        "DELETE FROM server_keys
         WHERE scope NOT IN (SELECT scope FROM server_instances WHERE scope IS NOT NULL)
           AND instance NOT IN (SELECT id FROM server_expired)",
        [],
    )?;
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

fn is_live(state: &ServerInstanceState) -> bool {
    matches!(
        state,
        ServerInstanceState::Starting {}
            | ServerInstanceState::Running {}
            | ServerInstanceState::Stopping {}
    )
}

#[cfg(test)]
mod tests;
