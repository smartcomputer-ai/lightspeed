//! Permanent names for model-visible resources. Neither direction checks access.
//! Resolve first, then use the same checks as for a caller-supplied canonical ID.
use std::collections::BTreeMap;

use crate::{PgStore, PgStoreError};

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum HandleKind {
    Session,
    Environment,
    Workspace,
}

impl HandleKind {
    fn key(self) -> &'static str {
        match self {
            Self::Session => "s",
            Self::Environment => "e",
            Self::Workspace => "w",
        }
    }

    fn format(self, number: i64) -> String {
        format!("@{}{number}", self.key())
    }

    fn parse(self, handle: &str) -> Option<i64> {
        let digits = handle.strip_prefix('@')?.strip_prefix(self.key())?;
        let number = digits.parse::<i64>().ok()?;
        (number > 0 && self.format(number) == handle).then_some(number)
    }
}

impl PgStore {
    /// Allocate only missing names. The unique index on number doubles as the
    /// counter since individual mappings are never removed.
    pub async fn resource_handles(
        &self,
        kind: HandleKind,
        ids: &[String],
    ) -> Result<BTreeMap<String, String>, PgStoreError> {
        if ids.is_empty() {
            return Ok(BTreeMap::new());
        }
        let universe = self.config.universe_id;
        let lookup = || {
            sqlx::query_as::<_, (String, i64)>(
                "SELECT resource_id, number FROM resource_handles
             WHERE universe_id = $1 AND kind = $2 AND resource_id = ANY($3)",
            )
            .bind(universe)
            .bind(kind.key())
            .bind(ids)
        };
        let mut result: BTreeMap<_, _> = lookup()
            .fetch_all(&self.pool)
            .await?
            .into_iter()
            .map(|(id, number)| (id, kind.format(number)))
            .collect();
        if ids.iter().all(|id| result.contains_key(id)) {
            return Ok(result);
        }
        let mut tx = self.pool.begin().await?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(format!("resource_handles:{universe}:{}", kind.key()))
            .execute(&mut *tx)
            .await?;
        // Recheck after acquiring the lock. Preserve first occurrence order
        // within a page even if several entries name the same resource.
        sqlx::query(
            "WITH wanted AS (
                SELECT id, min(pos) AS pos FROM unnest($3::text[]) WITH ORDINALITY AS u(id, pos)
                GROUP BY id
             ), last AS (
                SELECT COALESCE(max(number), 0) AS n FROM resource_handles
                WHERE universe_id = $1 AND kind = $2
             )
             INSERT INTO resource_handles (universe_id, kind, resource_id, number)
             SELECT $1, $2, id, n + row_number() OVER (ORDER BY pos) FROM wanted, last
             WHERE NOT EXISTS (SELECT FROM resource_handles
                 WHERE universe_id = $1 AND kind = $2 AND resource_id = id)",
        )
        .bind(universe)
        .bind(kind.key())
        .bind(ids)
        .execute(&mut *tx)
        .await?;
        result.extend(
            lookup()
                .fetch_all(&mut *tx)
                .await?
                .into_iter()
                .map(|(id, number)| (id, kind.format(number))),
        );
        tx.commit().await?;
        Ok(result)
    }

    pub async fn resource_handle(
        &self,
        kind: HandleKind,
        id: &str,
    ) -> Result<String, PgStoreError> {
        self.resource_handles(kind, &[id.to_owned()])
            .await?
            .remove(id)
            .ok_or_else(|| PgStoreError::Store {
                message: "missing resource handle after allocation".into(),
            })
    }

    /// Read only. Unknown, malformed and wrong-kind names have no entry.
    pub async fn resolve_handles(
        &self,
        kind: HandleKind,
        handles: &[String],
    ) -> Result<BTreeMap<String, String>, PgStoreError> {
        let numbers: Vec<_> = handles.iter().filter_map(|h| kind.parse(h)).collect();
        if numbers.is_empty() {
            return Ok(BTreeMap::new());
        }
        let rows = sqlx::query_as::<_, (i64, String)>(
            "SELECT number, resource_id FROM resource_handles
             WHERE universe_id = $1 AND kind = $2 AND number = ANY($3)",
        )
        .bind(self.config.universe_id)
        .bind(kind.key())
        .bind(numbers)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(|(number, id)| (kind.format(number), id))
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::HandleKind::Session;

    #[test]
    fn only_positive_canonical_numbers_of_the_requested_kind() {
        assert_eq!(Session.parse("@s12"), Some(12));
        for invalid in [
            "@s0",
            "@s-1",
            "@s+1",
            "@s01",
            "@e1",
            "@s",
            "s1",
            "@s9223372036854775808",
        ] {
            assert_eq!(Session.parse(invalid), None);
        }
    }
}
