use super::*;

impl PgStore {
    /// Read the captured range while the same visible item is active. Each range has its
    /// own consistent snapshot so a parked reader never holds a transaction between frames.
    pub async fn read_visible_draft_range(
        &self,
        session: &SessionId,
        source: &DraftSource,
        item_id: &str,
        offset: u64,
        limit: usize,
    ) -> Result<Option<Vec<u8>>> {
        if limit > MAX_RANGE {
            return Err(rejected("draft read exceeds 1 MiB"));
        }
        let (run, turn, generation) = match source {
            DraftSource::Native {
                run_id,
                turn_id,
                attempt,
            } => (
                *run_id,
                Some(u64_to_i64(*turn_id, "turn id")?),
                attempt.to_string(),
            ),
            DraftSource::External {
                run_id,
                instance_id,
            } => (*run_id, None, instance_id.clone()),
        };
        let mut tx = self.pool.begin().await.map_err(db)?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        let row: Option<(i64, i64)> = sqlx::query_as(
            "SELECT i.id, i.byte_length FROM session_draft_items i
             JOIN sessions s USING (universe_id, session_id)
             WHERE i.universe_id = $1 AND i.session_id = $2 AND i.run_id = $3
               AND i.turn_id IS NOT DISTINCT FROM $4 AND i.generation = $5
               AND i.item_id = $6 AND i.kind IN ('assistant', 'reasoning', 'tool')
               AND s.deleted_at_ms IS NULL",
        )
        .bind(self.config.universe_id)
        .bind(session.as_str())
        .bind(u64_to_i64(run, "run id")?)
        .bind(turn)
        .bind(generation)
        .bind(item_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?;
        let start = u64_to_i64(offset, "draft offset")?;
        let end = start
            .checked_add(limit as i64)
            .ok_or_else(|| rejected("draft range overflow"))?;
        let data = match row {
            Some((id, len)) if end <= len => Some(bytes(&mut tx, id, start, end).await?),
            _ => None,
        };
        tx.commit().await.map_err(db)?;
        Ok(data)
    }
}
