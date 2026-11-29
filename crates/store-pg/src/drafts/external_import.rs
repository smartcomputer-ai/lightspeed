//! Durable import state of external agent journals. These rows hold the only
//! copy of an import's open transcript items, its checkpoint and its journal
//! cursor. The live preview items are a best-effort mirror of the visible
//! kinds: emptying the preview tables at any moment loses no content.
use super::*;

fn import_db(error: sqlx::Error) -> SessionStoreError {
    session_sql_error("external import", error)
}

async fn load(
    tx: &mut Tx<'_>,
    universe: Uuid,
    session: &SessionId,
    instance: &str,
) -> Result<Option<ExternalImportState>> {
    let row = sqlx::query(
        "SELECT cursor, receipt_from, receipt_expected_head, receipt_sealed, result_head, state
         FROM session_external_imports
         WHERE universe_id = $1 AND session_id = $2 AND instance_id = $3",
    )
    .bind(universe)
    .bind(session.as_str())
    .bind(instance)
    .fetch_optional(&mut **tx)
    .await
    .map_err(import_db)?;
    let Some(row) = row else {
        return Ok(None);
    };
    let receipt = match row.get::<Option<i64>, _>("receipt_from") {
        Some(from) => Some(ExternalImportReceipt {
            from: from as u64,
            expected_head: session_position_from_i64(row.get("receipt_expected_head"))?,
            sealed: row.get("receipt_sealed"),
        }),
        None => None,
    };
    Ok(Some(ExternalImportState {
        cursor: row.get::<i64, _>("cursor") as u64,
        head: session_position_from_i64(row.get("result_head"))?,
        state: row.get("state"),
        receipt,
    }))
}

async fn item_bytes(tx: &mut Tx<'_>, item: i64, start: i64, end: i64) -> Result<Vec<u8>> {
    if end <= start {
        return Ok(vec![]);
    }
    let first = start / BLOCK;
    let last = (end - 1) / BLOCK;
    let blocks: Vec<Vec<u8>> = sqlx::query_scalar(
        "SELECT data FROM session_external_import_blocks
         WHERE item = $1 AND block_no BETWEEN $2 AND $3 ORDER BY block_no",
    )
    .bind(item)
    .bind(first)
    .bind(last)
    .fetch_all(&mut **tx)
    .await
    .map_err(import_db)?;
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
        return Err(rejected("external import blocks are incomplete"));
    }
    Ok(data)
}

struct Owner<'a> {
    universe: Uuid,
    session: &'a SessionId,
    instance: &'a str,
}

/// The import commits in one transaction with its checkpoint, so every append
/// continues exactly where the stored item ends.
async fn append_item(tx: &mut Tx<'_>, owner: &Owner<'_>, block: &DraftBlock) -> Result<()> {
    if block.item_id.is_empty() || block.item_id.len() > SESSION_DRAFT_MAX_ITEM_ID_BYTES {
        return Err(rejected("invalid external import item id"));
    }
    if block.text.is_empty() {
        return Ok(());
    }
    let offset = u64_to_i64(block.offset, "import offset")?;
    let existing: Option<(i64, i64)> = sqlx::query_as(
        "SELECT id, byte_length FROM session_external_import_items
         WHERE universe_id = $1 AND session_id = $2 AND instance_id = $3 AND item_id = $4",
    )
    .bind(owner.universe)
    .bind(owner.session.as_str())
    .bind(owner.instance)
    .bind(&block.item_id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(import_db)?;
    let (item, len) = match existing {
        Some(found) => found,
        None => {
            let count: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM session_external_import_items
                 WHERE universe_id = $1 AND session_id = $2 AND instance_id = $3",
            )
            .bind(owner.universe)
            .bind(owner.session.as_str())
            .bind(owner.instance)
            .fetch_one(&mut **tx)
            .await
            .map_err(import_db)?;
            if count >= EXTERNAL_IMPORT_MAX_ITEMS as i64 {
                return Err(rejected("too many open external transcript items"));
            }
            let id = sqlx::query_scalar(
                "INSERT INTO session_external_import_items(universe_id, session_id, instance_id, item_id)
                 VALUES($1, $2, $3, $4)
                 RETURNING id",
            )
            .bind(owner.universe)
            .bind(owner.session.as_str())
            .bind(owner.instance)
            .bind(&block.item_id)
            .fetch_one(&mut **tx)
            .await
            .map_err(import_db)?;
            (id, 0)
        }
    };
    if offset != len {
        return Err(rejected(
            "external import append does not continue its item",
        ));
    }
    let mut suffix = block.text.as_bytes();
    let mut position = len;
    while !suffix.is_empty() {
        let (next, rest) = suffix.split_at(suffix.len().min((BLOCK - position % BLOCK) as usize));
        sqlx::query(
            "INSERT INTO session_external_import_blocks(item, block_no, data)
             VALUES($1, $2, $3)
             ON CONFLICT(item, block_no)
             DO UPDATE SET data = session_external_import_blocks.data || EXCLUDED.data",
        )
        .bind(item)
        .bind(position / BLOCK)
        .bind(next)
        .execute(&mut **tx)
        .await
        .map_err(import_db)?;
        position += next.len() as i64;
        suffix = rest;
    }
    sqlx::query("UPDATE session_external_import_items SET byte_length = $2 WHERE id = $1")
        .bind(item)
        .bind(position)
        .execute(&mut **tx)
        .await
        .map_err(import_db)?;
    Ok(())
}

async fn retire_item(tx: &mut Tx<'_>, owner: &Owner<'_>, item_id: &str) -> Result<()> {
    sqlx::query(
        "DELETE FROM session_external_import_items
         WHERE universe_id = $1 AND session_id = $2 AND instance_id = $3 AND item_id = $4",
    )
    .bind(owner.universe)
    .bind(owner.session.as_str())
    .bind(owner.instance)
    .bind(item_id)
    .execute(&mut **tx)
    .await
    .map_err(import_db)?;
    Ok(())
}

/// Mirror one mutation into the live preview. The preview may have been
/// emptied or be full; it then shows the item again only once it commits.
async fn mirror(tx: &mut Tx<'_>, scope: &Scope<'_>, mutation: &DraftMutation) -> Result<bool> {
    match mutation {
        DraftMutation::Append(block) if block.kind != DraftItemKind::Native => {
            match append_block(tx, scope, block.clone()).await {
                Ok(changed) => Ok(changed),
                Err(SessionStoreError::DataRejected { .. }) => Ok(false),
                Err(error) => Err(error),
            }
        }
        DraftMutation::Append(_) => Ok(false),
        DraftMutation::Retire { item_id } => {
            let removed = sqlx::query(
                "DELETE FROM session_draft_items
                 WHERE universe_id = $1 AND session_id = $2 AND run_id = $3 AND turn_id IS NULL
                   AND generation = $4 AND item_id = $5",
            )
            .bind(scope.universe)
            .bind(scope.session.as_str())
            .bind(scope.run)
            .bind(scope.generation)
            .bind(item_id)
            .execute(&mut **tx)
            .await
            .map_err(db)?;
            Ok(removed.rows_affected() > 0)
        }
    }
}

impl PgStore {
    pub(super) async fn load_external_import(
        &self,
        session: &SessionId,
        instance: &str,
    ) -> Result<ExternalImportState> {
        let mut tx = self.pool.begin().await.map_err(import_db)?;
        let state = load(&mut tx, self.config.universe_id, session, instance).await?;
        tx.commit().await.map_err(import_db)?;
        Ok(state.unwrap_or_default())
    }

    pub(super) async fn read_import_item(
        &self,
        session: &SessionId,
        instance: &str,
        item_id: &str,
        offset: u64,
        limit: usize,
    ) -> Result<Vec<u8>> {
        if limit > MAX_RANGE {
            return Err(rejected("external import read exceeds 1 MiB"));
        }
        let mut tx = self.pool.begin().await.map_err(import_db)?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
            .execute(&mut *tx)
            .await
            .map_err(import_db)?;
        let row: Option<(i64, i64)> = sqlx::query_as(
            "SELECT id, byte_length FROM session_external_import_items
             WHERE universe_id = $1 AND session_id = $2 AND instance_id = $3 AND item_id = $4",
        )
        .bind(self.config.universe_id)
        .bind(session.as_str())
        .bind(instance)
        .bind(item_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(import_db)?;
        let (item, len) = row.ok_or_else(|| rejected("external import item is unavailable"))?;
        let start = u64_to_i64(offset, "import offset")?.min(len);
        let result = item_bytes(
            &mut tx,
            item,
            start,
            start.saturating_add(limit as i64).min(len),
        )
        .await?;
        tx.commit().await.map_err(import_db)?;
        Ok(result)
    }

    pub(super) async fn commit_import(
        &self,
        session: &SessionId,
        commit: ExternalImportCommit,
    ) -> Result<Option<SessionPosition>> {
        let universe = self.config.universe_id;
        let mut tx = self.pool.begin().await.map_err(import_db)?;
        let (engine, head) = lock_session(&mut tx, universe, session).await?;
        if engine != "external" {
            return Err(rejected("journal imports require an external session"));
        }
        let prior = load(&mut tx, universe, session, &commit.instance_id).await?;
        if let Some(prior) = &prior
            && prior.cursor == commit.through
            && prior.receipt.as_ref()
                == Some(&ExternalImportReceipt {
                    from: commit.expected_cursor,
                    expected_head: commit.expected_head.clone(),
                    sealed: commit.sealed,
                })
        {
            return Ok(prior.head.clone());
        }
        if head != commit.expected_head {
            return Err(SessionStoreError::ExpectedHeadMismatch {
                session_id: session.clone(),
                expected: commit.expected_head,
                actual: head,
            });
        }
        if commit.through < commit.expected_cursor {
            return Err(rejected("external import moves its journal cursor back"));
        }
        if prior.as_ref().map_or(0, |prior| prior.cursor) != commit.expected_cursor {
            return Err(rejected("external import does not follow its checkpoint"));
        }
        if serde_json::to_vec(&commit.state)
            .map_err(|_| rejected("invalid external import checkpoint"))?
            .len()
            > MAX_RANGE
        {
            return Err(rejected("external import checkpoint exceeds 1 MiB"));
        }
        if prior.is_none() {
            // One agent process runs per session. A new one starts only after
            // its predecessor's run ended, which sealed what it could.
            sqlx::query(
                "DELETE FROM session_external_imports
                 WHERE universe_id = $1 AND session_id = $2 AND instance_id <> $3",
            )
            .bind(universe)
            .bind(session.as_str())
            .bind(&commit.instance_id)
            .execute(&mut *tx)
            .await
            .map_err(import_db)?;
            sqlx::query(
                "INSERT INTO session_external_imports(universe_id, session_id, instance_id, cursor, state)
                 VALUES($1, $2, $3, 0, 'null')",
            )
            .bind(universe)
            .bind(session.as_str())
            .bind(&commit.instance_id)
            .execute(&mut *tx)
            .await
            .map_err(import_db)?;
        }
        let owner = Owner {
            universe,
            session,
            instance: &commit.instance_id,
        };
        let run = commit
            .run_id
            .map(|run| u64_to_i64(run, "run_id"))
            .transpose()?;
        let mut preview_changed = false;
        for mutation in &commit.mutations {
            let run = run.ok_or_else(|| rejected("external import item needs a run id"))?;
            match mutation {
                DraftMutation::Append(block) => append_item(&mut tx, &owner, block).await?,
                DraftMutation::Retire { item_id } => retire_item(&mut tx, &owner, item_id).await?,
            }
            let scope = Scope {
                universe,
                session,
                run,
                turn: None,
                generation: &commit.instance_id,
            };
            preview_changed |= mirror(&mut tx, &scope, mutation).await?;
        }
        let (result_head, mut changes) = if commit.events.is_empty() {
            (head, Vec::new())
        } else {
            let (result, changes) = self
                .append_session_in_tx(
                    &mut tx,
                    AppendSessionEvents {
                        session_id: session.clone(),
                        expected_head: head.clone(),
                        events: commit.events,
                    },
                )
                .await?;
            (
                result
                    .entries
                    .last()
                    .map(|entry| entry.position.clone())
                    .or(head),
                changes,
            )
        };
        if preview_changed {
            bump(&mut tx, universe, session).await?;
            changes.push(Change::new(
                universe,
                ChangeKind::SessionDraft,
                session.as_str(),
            ));
        }
        sqlx::query(
            "UPDATE session_external_imports
             SET cursor = $4, receipt_from = $5, receipt_expected_head = $6, receipt_sealed = $7,
                 result_head = $8, state = $9
             WHERE universe_id = $1 AND session_id = $2 AND instance_id = $3",
        )
        .bind(universe)
        .bind(session.as_str())
        .bind(&commit.instance_id)
        .bind(u64_to_i64(commit.through, "journal cursor")?)
        .bind(u64_to_i64(commit.expected_cursor, "journal cursor")?)
        .bind(commit.expected_head.as_ref().map(|p| p.seq.as_u64() as i64))
        .bind(commit.sealed)
        .bind(result_head.as_ref().map(|p| p.seq.as_u64() as i64))
        .bind(commit.state)
        .execute(&mut *tx)
        .await
        .map_err(import_db)?;
        tx.commit().await.map_err(import_db)?;
        for change in changes {
            self.changes.publish(change);
        }
        Ok(result_head)
    }
}
