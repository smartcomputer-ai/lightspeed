//! Access records core keeps: who started a session or created a bot, and
//! which sessions are shared with the universe. Core holds no identities: actors are opaque strings a key asserted.
//!
//! A session's root is its `origin_root_session_id`, or the session itself;
//! a bot's session follows its bot, which is shared. Lineage is written only
//! by the runtime, so decisions may read it.

// Formatted SQL uses internal schema fragments; request values use bind parameters.
use api::{Attribution, ResourceAccessSummary, ResourceRef, Visibility};
use serde_json::json;
use sqlx::{PgPool, Row};
use uuid::Uuid;

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("access store failed: {0}")]
pub struct AccessStoreError(String);

/// What internal work's decision about a target reads: who controls it and
/// the audience of its root, from the target's own row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResourceAccess {
    pub resource: ResourceRef,
    /// The bot whose worker controls it, if any.
    pub bot: Option<String>,
    /// The session that admitted it as a delegated child, if any.
    pub parent: Option<String>,
    /// The root whose audience it follows: itself, its root session, or its
    /// bot.
    pub root: ResourceRef,
    pub audience: ResourceAccessSummary,
}

impl ResourceAccess {
    /// A universe resource, or a bot: its own root, shared.
    pub fn shared(resource: ResourceRef, created_by: Option<Attribution>) -> Self {
        Self {
            bot: None,
            parent: None,
            root: resource.clone(),
            resource,
            audience: ResourceAccessSummary {
                visibility: Visibility::Universe,
                created_by,
            },
        }
    }
}

#[derive(Clone)]
pub struct PgAccessStore {
    changes: std::sync::Arc<crate::changes::ChangeBus>,
    pub(crate) pool: PgPool,
}

fn error(error: impl std::fmt::Display) -> AccessStoreError {
    AccessStoreError(error.to_string())
}

/// Joins the root of session `s` as `r`. A left join: a root that is gone
/// leaves its tree unshared and created by no one.
pub(crate) const SESSION_ROOT_JOIN: &str = "LEFT JOIN sessions r ON r.universe_id = s.universe_id AND r.deleted_at_ms IS NULL AND r.session_id = COALESCE(s.origin_root_session_id, s.session_id)";

/// A root without a recorded visibility reads as unshared.
pub(crate) const SESSION_VISIBILITY: &str = "COALESCE(r.visibility, 'restricted')";

/// The summary columns a session list selects, aliased so they never collide
/// with the session's own.
pub(crate) fn session_summary_columns() -> String {
    format!("{SESSION_VISIBILITY} AS access_visibility, r.created_by AS access_created_by")
}

pub(crate) fn summary_from_row(
    row: &sqlx::postgres::PgRow,
) -> Result<ResourceAccessSummary, AccessStoreError> {
    let visibility: String = row.try_get("access_visibility").map_err(error)?;
    Ok(ResourceAccessSummary {
        visibility: Visibility::parse(&visibility)
            .ok_or_else(|| error(format!("unknown visibility {visibility}")))?,
        created_by: created_by_from_row(row, "access_created_by")?,
    })
}

pub(crate) fn created_by_from_row(
    row: &sqlx::postgres::PgRow,
    column: &str,
) -> Result<Option<Attribution>, AccessStoreError> {
    row.try_get::<Option<serde_json::Value>, _>(column)
        .map_err(error)?
        .map(serde_json::from_value)
        .transpose()
        .map_err(error)
}

/// `column` holds the attribution of the actor bound at `$bind`.
pub(crate) fn actor_match(column: &'static str, bind: usize) -> String {
    format!("{column} = jsonb_build_object('kind', 'actor', 'id', ${bind}::text)")
}

/// What a list of sessions is narrowed to, by the audience of each
/// session's root. Every present filter applies. Core applies what it is
/// asked; deciding who may see what belongs to whoever asserts actors.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AccessFilter {
    /// Only work shared with the universe or whose root this actor created.
    pub visible_to: Option<String>,
    /// Internal work: only work shared with the universe or under this root.
    pub within_root: Option<ResourceRef>,
}

impl AccessFilter {
    /// The predicates over session `s` and its root `r`, binding `$p` through
    /// `$p+2`, and a binder for the values in order.
    pub(crate) fn session_clause(&self, p: usize) -> (String, AccessFilterBinds) {
        let clause = format!(
            "AND (${p}::text IS NULL OR {SESSION_VISIBILITY} = 'universe' OR {visible_to})
             AND (${root_kind}::text IS NULL OR {SESSION_VISIBILITY} = 'universe'
                  OR (${root_kind} = 'session'
                      AND COALESCE(s.origin_root_session_id, s.session_id) = ${root_id}))",
            visible_to = actor_match("r.created_by", p),
            root_kind = p + 1,
            root_id = p + 2,
        );
        (
            clause,
            AccessFilterBinds {
                visible_to: self.visible_to.clone(),
                root_kind: self.within_root.as_ref().map(ResourceRef::kind),
                root_id: self.within_root.as_ref().map(|root| root.id().to_owned()),
            },
        )
    }
}

/// The three values `AccessFilter::session_clause` binds, in order.
pub(crate) struct AccessFilterBinds {
    visible_to: Option<String>,
    root_kind: Option<&'static str>,
    root_id: Option<String>,
}

impl AccessFilterBinds {
    pub(crate) fn bind<'q>(
        self,
        query: sqlx::query::Query<'q, sqlx::Postgres, sqlx::postgres::PgArguments>,
    ) -> sqlx::query::Query<'q, sqlx::Postgres, sqlx::postgres::PgArguments> {
        query
            .bind(self.visible_to)
            .bind(self.root_kind)
            .bind(self.root_id)
    }
}

/// The content row a resource names. A deleted profile keeps its row and is left out.
fn content_table(resource: &ResourceRef) -> (&'static str, &'static str) {
    match resource {
        ResourceRef::Session(_) => ("sessions", "session_id"),
        ResourceRef::Bot(_) => ("bots", "bot_id"),
        ResourceRef::Profile(_) => (
            "(SELECT universe_id, profile_id FROM agent_profiles WHERE deleted_at_ms IS NULL) p",
            "profile_id",
        ),
        ResourceRef::Workspace(_) => ("vfs_workspaces", "workspace_id"),
        ResourceRef::Environment(_) => ("environments", "environment_id"),
        ResourceRef::McpServer(_) => ("mcp_servers", "server_id"),
    }
}

impl PgAccessStore {
    pub fn with_changes(mut self, changes: std::sync::Arc<crate::changes::ChangeBus>) -> Self {
        self.changes = changes;
        self
    }

    fn publish_sessions(&self, universe: Uuid, rows: Vec<(String, i64)>) {
        for (id, revision) in rows {
            let mut change =
                crate::changes::Change::new(universe, crate::changes::ChangeKind::Session, id);
            change.rev = u64::try_from(revision).ok();
            self.changes.publish(change);
        }
    }

    pub fn new(pool: PgPool) -> Self {
        Self {
            pool,
            changes: Default::default(),
        }
    }

    /// Whether the resource exists in the universe.
    pub async fn resource_exists(
        &self,
        universe: Uuid,
        resource: &ResourceRef,
    ) -> Result<bool, AccessStoreError> {
        if matches!(resource, ResourceRef::Session(_)) {
            return Ok(self
                .session_access(universe, resource.id())
                .await?
                .is_some());
        }
        let (table, id_column) = content_table(resource);
        sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT EXISTS(SELECT 1 FROM {table} WHERE universe_id=$1 AND {id_column}=$2)"
        )))
        .bind(universe)
        .bind(resource.id())
        .fetch_one(&self.pool)
        .await
        .map_err(error)
    }

    /// Record who started a session and set its audience. The first stamp wins.
    pub async fn stamp_session(
        &self,
        universe: Uuid,
        session: &str,
        created_by: &Attribution,
        visibility: Option<Visibility>,
    ) -> Result<(), AccessStoreError> {
        self.record_session_start(universe, session, created_by, visibility, None)
            .await
    }

    /// Record the bot's ownership and the root session's shared audience together.
    pub async fn stamp_bot_session(
        &self,
        universe: Uuid,
        session: &str,
        created_by: &Attribution,
        bot: &str,
    ) -> Result<(), AccessStoreError> {
        self.record_session_start(
            universe,
            session,
            created_by,
            Some(Visibility::Universe),
            Some(bot),
        )
        .await
    }

    async fn record_session_start(
        &self,
        universe: Uuid,
        session: &str,
        created_by: &Attribution,
        visibility: Option<Visibility>,
        bot: Option<&str>,
    ) -> Result<(), AccessStoreError> {
        let rows = sqlx::query_as::<_, (String, i64)>(
            "WITH changed AS (
                UPDATE sessions SET created_by = $3, visibility = $4, revision = revision + 1
                WHERE universe_id = $1 AND session_id = $2 AND deleted_at_ms IS NULL
                  AND created_by IS NULL AND origin_root_session_id IS NULL
                RETURNING session_id, revision
             ), owner AS (
                INSERT INTO bot_sessions (universe_id, root_session_id, bot_id)
                SELECT $1, session_id, $5 FROM changed WHERE $5::text IS NOT NULL
             ), children AS (
                UPDATE sessions SET revision = revision + 1
                WHERE universe_id = $1 AND origin_root_session_id IN (SELECT session_id FROM changed)
                  AND deleted_at_ms IS NULL
                RETURNING session_id, revision
             )
             SELECT * FROM changed UNION ALL SELECT * FROM children",
        )
        .bind(universe)
        .bind(session)
        .bind(json!(created_by))
        .bind(visibility.map(Visibility::as_str))
        .bind(bot)
        .fetch_all(&self.pool)
        .await
        .map_err(error)?;
        let changed = !rows.is_empty();
        self.publish_sessions(universe, rows);
        if changed && let Some(bot) = bot {
            self.changes.publish(crate::changes::Change::new(
                universe,
                crate::changes::ChangeKind::Bot,
                bot,
            ));
        }
        Ok(())
    }

    /// Record who created a bot, once.
    pub async fn stamp_bot(
        &self,
        universe: Uuid,
        bot: &str,
        created_by: &Attribution,
    ) -> Result<(), AccessStoreError> {
        sqlx::query(
            "UPDATE bots SET created_by = $3 WHERE universe_id = $1 AND bot_id = $2 AND created_by IS NULL",
        )
        .bind(universe)
        .bind(bot)
        .bind(json!(created_by))
        .execute(&self.pool)
        .await
        .map_err(error)?;
        self.changes.publish(crate::changes::Change::new(
            universe,
            crate::changes::ChangeKind::Bot,
            bot,
        ));
        Ok(())
    }

    /// Who controls a session and the audience of its root.
    pub async fn session_access(
        &self,
        universe: Uuid,
        session: &str,
    ) -> Result<Option<ResourceAccess>, AccessStoreError> {
        let summary = session_summary_columns();
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT s.origin_parent_session_id, COALESCE(s.origin_root_session_id, s.session_id) AS root_session_id,
                    owner.bot_id AS root_bot_id, {summary}
             FROM sessions s {SESSION_ROOT_JOIN}
             LEFT JOIN bot_sessions owner ON owner.universe_id = r.universe_id AND owner.root_session_id = r.session_id
             WHERE s.deleted_at_ms IS NULL AND s.universe_id = $1 AND s.session_id = $2"
        )))
        .bind(universe)
        .bind(session)
        .fetch_optional(&self.pool)
        .await
        .map_err(error)?;
        let Some(row) = row else {
            return Ok(None);
        };
        let bot: Option<String> = row.try_get("root_bot_id").map_err(error)?;
        Ok(Some(ResourceAccess {
            resource: ResourceRef::Session(session.to_owned()),
            root: match &bot {
                Some(bot) => ResourceRef::Bot(bot.clone()),
                None => ResourceRef::Session(row.try_get("root_session_id").map_err(error)?),
            },
            bot,
            parent: row.try_get("origin_parent_session_id").map_err(error)?,
            audience: summary_from_row(&row)?,
        }))
    }

    /// A bot's access facts; `None` when it does not exist.
    pub async fn bot_access(
        &self,
        universe: Uuid,
        bot: &str,
    ) -> Result<Option<ResourceAccess>, AccessStoreError> {
        let row = sqlx::query("SELECT created_by FROM bots WHERE universe_id = $1 AND bot_id = $2")
            .bind(universe)
            .bind(bot)
            .fetch_optional(&self.pool)
            .await
            .map_err(error)?;
        row.map(|row| {
            Ok(ResourceAccess::shared(
                ResourceRef::Bot(bot.to_owned()),
                created_by_from_row(&row, "created_by")?,
            ))
        })
        .transpose()
    }

    /// Share an unshared root session with the universe. Returns whether it
    /// changed; `false` when it is already shared, a bot's session, or a
    /// delegated child.
    pub async fn share_session(
        &self,
        universe: Uuid,
        session: &str,
    ) -> Result<bool, AccessStoreError> {
        let rows = sqlx::query_as::<_, (String, i64)>(
            "WITH changed AS (UPDATE sessions SET visibility = 'universe', revision=revision+1
             WHERE deleted_at_ms IS NULL AND universe_id = $1 AND session_id = $2 AND origin_root_session_id IS NULL
               AND COALESCE(visibility, 'restricted') = 'restricted' RETURNING session_id,revision),
             children AS (UPDATE sessions SET revision=revision+1 WHERE universe_id=$1 AND origin_root_session_id IN (SELECT session_id FROM changed) AND deleted_at_ms IS NULL RETURNING session_id,revision)
             SELECT * FROM changed UNION ALL SELECT * FROM children",
        )
        .bind(universe)
        .bind(session)
        .fetch_all(&self.pool)
        .await
        .map_err(error)?;
        let changed = !rows.is_empty();
        self.publish_sessions(universe, rows);
        Ok(changed)
    }

    /// Make a shared root session unshared again: visible to its creator and
    /// to those who reach unshared work. Returns whether it changed; `false`
    /// when it is not shared, a bot's session, or a delegated child.
    pub async fn unshare_session(
        &self,
        universe: Uuid,
        session: &str,
    ) -> Result<bool, AccessStoreError> {
        let rows = sqlx::query_as::<_, (String, i64)>(
            "WITH changed AS (UPDATE sessions SET visibility = 'restricted', revision=revision+1
             WHERE deleted_at_ms IS NULL AND universe_id = $1 AND session_id = $2 AND origin_root_session_id IS NULL
               AND visibility = 'universe'
               AND NOT EXISTS (SELECT 1 FROM bot_sessions b WHERE b.universe_id = $1 AND b.root_session_id = $2)
             RETURNING session_id,revision),
             children AS (UPDATE sessions SET revision=revision+1 WHERE universe_id=$1 AND origin_root_session_id IN (SELECT session_id FROM changed) AND deleted_at_ms IS NULL RETURNING session_id,revision)
             SELECT * FROM changed UNION ALL SELECT * FROM children",
        )
        .bind(universe)
        .bind(session)
        .fetch_all(&self.pool)
        .await
        .map_err(error)?;
        let changed = !rows.is_empty();
        self.publish_sessions(universe, rows);
        Ok(changed)
    }

    /// The retention tree determines cascade deletion targets. It is broader
    /// than controller lineage: a history fork is its own root.
    pub async fn session_deletion_targets(
        &self,
        universe: Uuid,
        session: &str,
    ) -> Result<Vec<String>, AccessStoreError> {
        sqlx::query_scalar(
            "WITH RECURSIVE tree(session_id) AS (
            SELECT $2::text UNION SELECT child.session_id FROM sessions child JOIN tree parent
            ON (child.source_seq IS NOT NULL AND child.source_session_id=parent.session_id)
            OR child.origin_parent_session_id=parent.session_id WHERE child.universe_id=$1 AND child.deleted_at_ms IS NULL)
            SELECT session_id FROM tree",
        )
        .bind(universe)
        .bind(session)
        .fetch_all(&self.pool)
        .await
        .map_err(error)
    }
}
