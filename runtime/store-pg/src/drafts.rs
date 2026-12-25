//! Shared live session items. Writers serialize with the durable session append.
mod external_import;
mod visible;
use async_trait::async_trait;
use harness::{
    event_kind,
    session::{SessionId, SessionPosition, StoredSessionEntry},
    storage::*,
};
use sqlx::{Postgres, Row, Transaction};
use uuid::Uuid;

use crate::{
    PgStore,
    changes::{Change, ChangeKind},
    shared::{session_position_from_i64, session_sql_error, u64_to_i64},
};

const BLOCK: i64 = 16 * 1024;
const MAX_RANGE: usize = 1024 * 1024;
/// Longest a native preview write waits for the session row lock, which every
/// durable session append also takes.
const NATIVE_DRAFT_LOCK_TIMEOUT: &str = "2s";
/// Longest any one statement of a native preview write may run.
const NATIVE_DRAFT_STATEMENT_TIMEOUT: &str = "5s";

type Tx<'a> = Transaction<'a, Postgres>;
type Result<T> = std::result::Result<T, SessionStoreError>;

fn db(error: sqlx::Error) -> SessionStoreError {
    session_sql_error("session draft", error)
}
fn rejected(reason: &str) -> SessionStoreError {
    SessionStoreError::DataRejected {
        message: reason.into(),
    }
}
fn kind_name(kind: DraftItemKind) -> &'static str {
    match kind {
        DraftItemKind::Assistant => "assistant",
        DraftItemKind::Reasoning => "reasoning",
        DraftItemKind::Tool => "tool",
        DraftItemKind::Native => "native",
    }
}
fn parse_kind(name: &str) -> Result<DraftItemKind> {
    match name {
        "assistant" => Ok(DraftItemKind::Assistant),
        "reasoning" => Ok(DraftItemKind::Reasoning),
        "tool" => Ok(DraftItemKind::Tool),
        "native" => Ok(DraftItemKind::Native),
        _ => Err(rejected("invalid persisted draft kind")),
    }
}

const RUN_END: &[&str] = &[
    event_kind::RUN_COMPLETED,
    event_kind::RUN_FAILED,
    event_kind::RUN_CANCELLED,
    event_kind::RUN_FORCE_CANCELLED,
    event_kind::RUN_QUEUED_CANCELLED,
];
const TURN_END: &[&str] = &[
    event_kind::TURN_GENERATION_COMPLETED,
    event_kind::TURN_CANCELLED,
    event_kind::TURN_COMPLETED,
];

/// The catalog lock is also held by session event append. An invalidation only
/// follows commit, so subscribers can always reconcile using one snapshot.
async fn lock_session(
    tx: &mut Tx<'_>,
    universe: Uuid,
    session: &SessionId,
) -> Result<(String, Option<SessionPosition>)> {
    let row: Option<(String, Option<i64>)> = sqlx::query_as(
        "SELECT engine, head_seq
         FROM sessions
         WHERE universe_id = $1 AND session_id = $2 AND deleted_at_ms IS NULL FOR UPDATE",
    )
    .bind(universe)
    .bind(session.as_str())
    .fetch_optional(&mut **tx)
    .await
    .map_err(db)?;
    let (engine, head) = row.ok_or_else(|| SessionStoreError::SessionNotFound {
        session_id: session.clone(),
    })?;
    Ok((engine, session_position_from_i64(head)?))
}

async fn bump(tx: &mut Tx<'_>, universe: Uuid, session: &SessionId) -> Result<()> {
    sqlx::query(
        "UPDATE sessions SET draft_revision = draft_revision+1
         WHERE universe_id = $1 AND session_id = $2",
    )
    .bind(universe)
    .bind(session.as_str())
    .execute(&mut **tx)
    .await
    .map_err(db)?;
    Ok(())
}

pub(super) async fn retire_on_commit(
    tx: &mut Tx<'_>,
    universe: Uuid,
    session: &SessionId,
    entry: &StoredSessionEntry,
) -> Result<()> {
    let terminal = is_terminal_run_entry(entry);
    if !terminal && !TURN_END.contains(&entry.event.kind.as_str()) {
        return Ok(());
    }
    let Some(run) = entry
        .joins
        .get("run_id")
        .and_then(|id| id.parse::<i64>().ok())
    else {
        return Ok(());
    };
    let turn = if terminal {
        None
    } else {
        let Some(turn) = entry
            .joins
            .get("turn_id")
            .and_then(|id| id.parse::<i64>().ok())
        else {
            return Ok(());
        };
        Some(turn)
    };
    sqlx::query(
        "DELETE FROM session_draft_attempts
         WHERE universe_id = $1 AND session_id = $2 AND run_id = $3
           AND ($4::bigint IS NULL OR turn_id = $4)",
    )
    .bind(universe)
    .bind(session.as_str())
    .bind(run)
    .bind(turn)
    .execute(&mut **tx)
    .await
    .map_err(db)?;
    let removed = sqlx::query(
        "DELETE FROM session_draft_items
         WHERE universe_id = $1 AND session_id = $2 AND run_id = $3
           AND ($4::bigint IS NULL OR turn_id = $4)",
    )
    .bind(universe)
    .bind(session.as_str())
    .bind(run)
    .bind(turn)
    .execute(&mut **tx)
    .await
    .map_err(db)?;
    if removed.rows_affected() > 0 {
        bump(tx, universe, session).await?
    }
    Ok(())
}

async fn native_attempt(
    tx: &mut Tx<'_>,
    universe: Uuid,
    session: &SessionId,
    run: i64,
    turn: i64,
    attempt: i64,
) -> Result<(bool, bool)> {
    let current: Option<i64> = sqlx::query_scalar(
        "SELECT attempt
         FROM session_draft_attempts
         WHERE universe_id = $1 AND session_id = $2 AND run_id = $3 AND turn_id = $4",
    )
    .bind(universe)
    .bind(session.as_str())
    .bind(run)
    .bind(turn)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db)?;
    if let Some(old) = current
        && old >= attempt
    {
        return Ok((old == attempt, false));
    }
    if current.is_none() {
        let done: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT
             FROM session_events
             WHERE universe_id = $1 AND session_id = $2 AND entry_json#>>'{joins,run_id}' = $3 AND
                 (event_kind = ANY($4) OR (entry_json#>>'{joins,turn_id}' = $5 AND event_kind = ANY($6))))",
        )
        .bind(universe)
        .bind(session.as_str())
        .bind(run.to_string())
        .bind(RUN_END)
        .bind(turn.to_string())
        .bind(TURN_END)
        .fetch_one(&mut **tx)
        .await
        .map_err(db)?;
        if done {
            return Ok((false, false));
        }
    }
    sqlx::query(
        "INSERT INTO session_draft_attempts
         VALUES($1, $2, $3, $4, $5)
         ON CONFLICT (universe_id, session_id, run_id, turn_id)
         DO UPDATE SET attempt = EXCLUDED.attempt",
    )
    .bind(universe)
    .bind(session.as_str())
    .bind(run)
    .bind(turn)
    .bind(attempt)
    .execute(&mut **tx)
    .await
    .map_err(db)?;
    let removed = sqlx::query(
        "DELETE FROM session_draft_items
         WHERE universe_id = $1 AND session_id = $2 AND run_id = $3 AND turn_id = $4",
    )
    .bind(universe)
    .bind(session.as_str())
    .bind(run)
    .bind(turn)
    .execute(&mut **tx)
    .await
    .map_err(db)?;
    Ok((true, removed.rows_affected() > 0))
}

async fn bytes(tx: &mut Tx<'_>, item: i64, start: i64, end: i64) -> Result<Vec<u8>> {
    if end <= start {
        return Ok(vec![]);
    }
    let first = start / BLOCK;
    let last = (end - 1) / BLOCK;
    let blocks: Vec<Vec<u8>> = sqlx::query_scalar(
        "SELECT data FROM session_draft_blocks WHERE item = $1 AND block_no BETWEEN $2 AND $3 ORDER BY block_no",
    )
    .bind(item)
    .bind(first)
    .bind(last)
    .fetch_all(&mut **tx)
    .await
    .map_err(db)?;
    let mut data = Vec::with_capacity((end - start) as usize);
    for (index, block) in blocks.iter().enumerate() {
        let base = (first + index as i64) * BLOCK;
        let lo = (start - base).max(0) as usize;
        let hi = (end - base).min(block.len() as i64) as usize;
        if let Some(bytes) = block.get(lo..hi) {
            data.extend_from_slice(bytes);
        }
    }
    if data.len() as i64 != end - start {
        return Err(rejected("draft blocks are incomplete"));
    }
    Ok(data)
}

struct Scope<'a> {
    universe: Uuid,
    session: &'a SessionId,
    run: i64,
    turn: Option<i64>,
    generation: &'a str,
}

async fn append_block(tx: &mut Tx<'_>, scope: &Scope<'_>, block: DraftBlock) -> Result<bool> {
    if block.item_id.is_empty() || block.item_id.len() > SESSION_DRAFT_MAX_ITEM_ID_BYTES {
        return Err(rejected("invalid draft item id"));
    }
    if block.text.is_empty() {
        return Ok(false);
    }
    let offset = u64_to_i64(block.offset, "draft offset")?;
    let existing: Option<(i64, i64, String)> = sqlx::query_as(
        "SELECT id, byte_length, kind
         FROM session_draft_items
         WHERE universe_id = $1 AND session_id = $2 AND run_id = $3 AND turn_id IS NOT DISTINCT
         FROM $4 AND generation = $5 AND item_id = $6",
    )
    .bind(scope.universe)
    .bind(scope.session.as_str())
    .bind(scope.run)
    .bind(scope.turn)
    .bind(scope.generation)
    .bind(&block.item_id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db)?;
    let (item, len) = if let Some((item, len, kind)) = existing {
        if kind != kind_name(block.kind) {
            return Err(rejected("draft item kind changed"));
        }
        (item, len)
    } else {
        if offset != 0 {
            return Err(rejected("draft append starts past the end"));
        }
        let count: i64 = sqlx::query_scalar(
            "SELECT count(*)
             FROM session_draft_items
             WHERE universe_id = $1 AND session_id = $2 AND (kind = 'native') = $3",
        )
        .bind(scope.universe)
        .bind(scope.session.as_str())
        .bind(block.kind == DraftItemKind::Native)
        .fetch_one(&mut **tx)
        .await
        .map_err(db)?;
        if count >= SESSION_DRAFT_MAX_ITEMS as i64 {
            return Err(rejected("too many active draft items"));
        }
        let id = sqlx::query_scalar(
            "INSERT INTO session_draft_items(universe_id, session_id, run_id, turn_id, generation, item_id,
                 kind)
             VALUES($1, $2, $3, $4, $5, $6, $7)
             RETURNING id",
        )
        .bind(scope.universe)
        .bind(scope.session.as_str())
        .bind(scope.run)
        .bind(scope.turn)
        .bind(scope.generation)
        .bind(&block.item_id)
        .bind(kind_name(block.kind))
        .fetch_one(&mut **tx)
        .await
        .map_err(db)?;
        (id, 0)
    };
    if offset > len {
        return Err(rejected("draft append starts past the end"));
    }
    let input = block.text.as_bytes();
    let overlap = (len - offset).min(input.len() as i64);
    for (n, data) in input[..overlap as usize].chunks(MAX_RANGE).enumerate() {
        let position = offset + (n * MAX_RANGE) as i64;
        if bytes(tx, item, position, position + data.len() as i64).await? != data {
            return Err(rejected("conflicting draft append at an existing offset"));
        }
    }
    let mut suffix = &input[overlap as usize..];
    if suffix.is_empty() {
        return Ok(false);
    }
    let mut position = len;
    while !suffix.is_empty() {
        let (next, rest) = suffix.split_at(suffix.len().min((BLOCK - position % BLOCK) as usize));
        sqlx::query(
            "INSERT INTO session_draft_blocks(item, block_no, data)
             VALUES($1, $2, $3)
             ON CONFLICT(item, block_no)
             DO UPDATE SET data = session_draft_blocks.data || EXCLUDED.data",
        )
        .bind(item)
        .bind(position / BLOCK)
        .bind(next)
        .execute(&mut **tx)
        .await
        .map_err(db)?;
        position += next.len() as i64;
        suffix = rest;
    }
    sqlx::query("UPDATE session_draft_items SET byte_length=$2 WHERE id=$1")
        .bind(item)
        .bind(position)
        .execute(&mut **tx)
        .await
        .map_err(db)?;
    Ok(true)
}

impl PgStore {
    async fn native_draft_write(
        &self,
        session: &SessionId,
        source: &DraftSource,
        block: Option<DraftBlock>,
    ) -> Result<()> {
        let DraftSource::Native {
            run_id,
            turn_id,
            attempt,
        } = source
        else {
            return Err(rejected("external drafts require a journal page"));
        };
        let universe = self.config.universe_id;
        let run = u64_to_i64(*run_id, "run_id")?;
        let turn = u64_to_i64(*turn_id, "turn_id")?;
        let mut tx = self.pool.begin().await.map_err(db)?;
        // A preview write gives way to the session's durable appends rather
        // than queue behind them; its writer disables the preview instead.
        sqlx::query(
            "SELECT set_config('lock_timeout', $1, true),
                    set_config('statement_timeout', $2, true)",
        )
        .bind(NATIVE_DRAFT_LOCK_TIMEOUT)
        .bind(NATIVE_DRAFT_STATEMENT_TIMEOUT)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        let (engine, _) = lock_session(&mut tx, universe, session).await?;
        if engine != "core" {
            return Err(rejected("native drafts require a core session"));
        }
        let (active, mut changed) =
            native_attempt(&mut tx, universe, session, run, turn, i64::from(*attempt)).await?;
        if active && let Some(block) = block {
            let generation = attempt.to_string();
            changed |= append_block(
                &mut tx,
                &Scope {
                    universe,
                    session,
                    run,
                    turn: Some(turn),
                    generation: &generation,
                },
                block,
            )
            .await?;
        }
        if changed {
            bump(&mut tx, universe, session).await?;
        }
        tx.commit().await.map_err(db)?;
        if changed {
            self.changed(ChangeKind::SessionDraft, session.as_str());
        }
        Ok(())
    }
}

#[async_trait]
impl SessionDraftStore for PgStore {
    async fn begin_draft_attempt(&self, session: &SessionId, source: &DraftSource) -> Result<()> {
        self.native_draft_write(session, source, None).await
    }
    async fn append_draft(
        &self,
        session: &SessionId,
        source: &DraftSource,
        block: DraftBlock,
    ) -> Result<()> {
        self.native_draft_write(session, source, Some(block)).await
    }
    async fn draft_snapshot(&self, session: &SessionId) -> Result<DraftSnapshot> {
        let universe = self.config.universe_id;
        let mut tx = self.pool.begin().await.map_err(db)?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        let (head, revision): (Option<i64>, i64) = sqlx::query_as(
            "SELECT head_seq, draft_revision
             FROM sessions
             WHERE universe_id = $1 AND session_id = $2 AND deleted_at_ms IS NULL",
        )
        .bind(universe)
        .bind(session.as_str())
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?
        .ok_or_else(|| SessionStoreError::SessionNotFound {
            session_id: session.clone(),
        })?;
        let rows = sqlx::query(
            "SELECT id, run_id, turn_id, generation, item_id, kind, byte_length
             FROM session_draft_items
             WHERE universe_id = $1 AND session_id = $2 AND kind<>'native'
             ORDER BY id",
        )
        .bind(universe)
        .bind(session.as_str())
        .fetch_all(&mut *tx)
        .await
        .map_err(db)?;
        let mut items = Vec::with_capacity(rows.len());
        for row in rows {
            let end = row.get::<i64, _>("byte_length");
            let start = (end - SESSION_DRAFT_SNAPSHOT_BYTES as i64).max(0);
            let data = bytes(&mut tx, row.get("id"), start, end).await?;
            let skip = data.iter().take_while(|byte| **byte & 0xc0 == 0x80).count();
            let text = std::str::from_utf8(&data[skip..])
                .map_err(|_| rejected("draft is invalid UTF-8"))?
                .to_owned();
            items.push(DraftItemSnapshot {
                run_id: row.get::<i64, _>("run_id") as u64,
                turn_id: row.get::<Option<i64>, _>("turn_id").map(|x| x as u64),
                generation: row.get("generation"),
                item_id: row.get("item_id"),
                kind: parse_kind(row.get("kind"))?,
                text,
                start_offset: start as u64 + skip as u64,
                end_offset: end as u64,
            });
        }
        tx.commit().await.map_err(db)?;
        Ok(DraftSnapshot {
            head: session_position_from_i64(head)?,
            revision: revision as u64,
            items,
        })
    }

    async fn external_import_state(
        &self,
        session: &SessionId,
        instance_id: &str,
    ) -> Result<ExternalImportState> {
        self.load_external_import(session, instance_id).await
    }

    async fn commit_external_import(
        &self,
        session: &SessionId,
        commit: ExternalImportCommit,
    ) -> Result<Option<SessionPosition>> {
        self.commit_import(session, commit).await
    }

    async fn read_external_import_item(
        &self,
        session: &SessionId,
        instance_id: &str,
        item_id: &str,
        offset: u64,
        limit: usize,
    ) -> Result<Vec<u8>> {
        self.read_import_item(session, instance_id, item_id, offset, limit)
            .await
    }
}
