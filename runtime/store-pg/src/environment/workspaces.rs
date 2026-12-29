//! Connected workspaces of environments.
//!
//! What a caller changes locks the environment's row, like the other settings.
//! What a sync records is one conditional statement: it counts only while the
//! connection is the same and no later sync has started.

use std::time::Duration;

use environment_protocol::data::folder::FolderAccess;
use environments::{
    CommandFolder, CommandFolders, EnvironmentWorkspaceRecord, EnvironmentWorkspaceStore,
    FailWorkspaceSync, FinishWorkspaceSync, PutEnvironmentWorkspaces, ReplacedFiles,
    ReplacedWorkspaceFile, SyncNeed, VfsWorkspaceId, WORKSPACE_NOTICE_RETENTION_MS,
    WorkspaceConnection, WorkspaceNotice, WorkspaceSyncState, WorkspaceSyncStatus, WorkspaceSynced,
    clean_state_message, connection_not_found, folder_path_str, parse_folder_path,
    require_connectable,
};
use harness::{BlobRef, SessionId};
use vfs::{CommitWorkspace, VfsCatalogError, VfsWorkspaceRecord};

use super::*;
use crate::{changes::ChangeKind, vfs::catalog_sql_error};

const WORKSPACE_COLUMNS: &str = r#"
    environment_id, workspace_id, connection, path, access, description, patterns, limits_json,
    metadata_json, disconnect_by_ms, created_at_ms, updated_at_ms, status, message, since_ms,
    outdated_since_ms, epoch, established, folder_path, synced_state, synced_revision,
    synced_digest, synced_at_ms, left_behind_json, refused_json, awaits_earlier_changes, requested,
    save_requested, requested_since_ms, completed, failed, failed_revision, away
"#;

pub(crate) const WORKSPACE_FK: &str = "environment_workspaces_workspace_fk";

/// For a statement that adds a request: since when somebody waits.
const REQUESTED_SINCE: &str = "CASE WHEN requested > GREATEST(completed, failed) THEN requested_since_ms ELSE (extract(epoch FROM clock_timestamp()) * 1000)::bigint END";

/// More than anybody reads.
const MAX_LISTED_NOTICES: i64 = 200;

const NOW_MS: &str = "(extract(epoch FROM clock_timestamp()) * 1000)::bigint";

/// The connection that a statement is about, `$1` to `$4`.
const THIS_CONNECTION: &str =
    "universe_id = $1 AND environment_id = $2 AND workspace_id = $3 AND connection = $4";

impl PgStore {
    fn environment_changed(&self, environment_id: &EnvironmentId) {
        self.changed(ChangeKind::Environment, environment_id.as_str());
    }

    fn sync_changed(&self, environment_id: &EnvironmentId) {
        self.changed(ChangeKind::EnvironmentSync, environment_id.as_str());
    }

    /// The environments that `workspace_id` is connected to.
    pub(crate) async fn environments_of_workspace(
        &self,
        workspace_id: &VfsWorkspaceId,
    ) -> Result<Vec<String>, sqlx::Error> {
        sqlx::query_scalar(
            "SELECT environment_id FROM environment_workspaces WHERE universe_id = $1 AND workspace_id = $2 ORDER BY environment_id",
        )
        .bind(self.config.universe_id)
        .bind(workspace_id.as_str())
        .fetch_all(&self.pool)
        .await
    }

    async fn change_syncs(
        &self,
        environment_id: &EnvironmentId,
        action: &str,
        query: sqlx::query::Query<'_, Postgres, sqlx::postgres::PgArguments>,
    ) -> Result<bool, EnvironmentRegistryError> {
        let changed = query
            .execute(&self.pool)
            .await
            .map_err(|error| sql_error(action, error))?
            .rows_affected()
            > 0;
        if changed {
            self.sync_changed(environment_id);
        }
        Ok(changed)
    }
}

/// Unused connection numbers, for at most `count` new connections.
pub(super) async fn connection_numbers(
    tx: &mut Transaction<'_, Postgres>,
    count: usize,
) -> Result<Vec<u64>, EnvironmentRegistryError> {
    if count == 0 {
        return Ok(Vec::new());
    }
    let numbers: Vec<i64> = sqlx::query_scalar(
        "SELECT nextval('environment_workspace_connections') FROM generate_series(1, $1)",
    )
    .bind(count_i64(count))
    .fetch_all(&mut **tx)
    .await
    .map_err(|error| sql_error("number workspace connections", error))?;
    numbers.into_iter().map(unsigned).collect()
}

/// End every connection of an environment that is going away.
pub(super) async fn end_connections(
    tx: &mut Transaction<'_, Postgres>,
    universe_id: Uuid,
    environment_id: &EnvironmentId,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        r#"
        WITH notices AS (
            DELETE FROM environment_workspace_notices WHERE universe_id = $1 AND environment_id = $2
        ), listeners AS (
            DELETE FROM environment_workspace_listeners WHERE universe_id = $1 AND environment_id = $2
        ), leases AS (
            DELETE FROM environment_sync_leases WHERE universe_id = $1 AND environment_id = $2
        )
        DELETE FROM environment_workspaces WHERE universe_id = $1 AND environment_id = $2
        "#,
    )
    .bind(universe_id)
    .bind(environment_id.as_str())
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Write what a caller may change. What syncs record stays as it is, apart from the
/// request that a change makes, and from a sync under way that may not go on. A record
/// with another connection number replaces the row.
pub(super) async fn upsert_connection(
    tx: &mut Transaction<'_, Postgres>,
    universe_id: Uuid,
    record: &EnvironmentWorkspaceRecord,
) -> Result<(), EnvironmentRegistryError> {
    sqlx::query(
        "DELETE FROM environment_workspaces WHERE universe_id = $1 AND environment_id = $2 AND workspace_id = $3 AND connection <> $4",
    )
    .bind(universe_id)
    .bind(record.environment_id.as_str())
    .bind(record.workspace_id.as_str())
    .bind(signed(record.connection)?)
    .execute(&mut **tx)
    .await
    .map_err(|error| sql_error("replace environment workspace", error))?;
    sqlx::query(
        r#"
        INSERT INTO environment_workspaces (
            universe_id, environment_id, workspace_id, connection, path, access, description,
            patterns, limits_json, metadata_json, created_at_ms, updated_at_ms, status, since_ms,
            requested, established, folder_path, awaits_earlier_changes,
            requested_since_ms
        ) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17,$18,$19)
        ON CONFLICT (universe_id, environment_id, workspace_id) DO UPDATE SET
            access = EXCLUDED.access, description = EXCLUDED.description,
            patterns = EXCLUDED.patterns, limits_json = EXCLUDED.limits_json,
            metadata_json = EXCLUDED.metadata_json, updated_at_ms = EXCLUDED.updated_at_ms,
            requested = GREATEST(environment_workspaces.requested, EXCLUDED.requested),
            requested_since_ms = EXCLUDED.requested_since_ms,
            epoch = environment_workspaces.epoch + CASE
                WHEN environment_workspaces.access = 'edit' AND EXCLUDED.access = 'read' THEN 1
                ELSE 0
            END,
            awaits_earlier_changes = EXCLUDED.access = 'read' AND CASE
                WHEN environment_workspaces.access = 'edit' THEN environment_workspaces.established
                ELSE environment_workspaces.awaits_earlier_changes
            END,
            failed_revision = CASE
                WHEN EXCLUDED.requested > environment_workspaces.requested THEN NULL
                ELSE environment_workspaces.failed_revision
            END
        "#,
    )
    .bind(universe_id)
    .bind(record.environment_id.as_str())
    .bind(record.workspace_id.as_str())
    .bind(signed(record.connection)?)
    .bind(folder_path_str(&record.path))
    .bind(access_str(record.access))
    .bind(record.description.as_deref())
    .bind(&record.patterns)
    .bind(json_value("encode workspace limits", &record.limits)?)
    .bind(metadata_filter_json(&record.metadata))
    .bind(record.created_at_ms)
    .bind(record.updated_at_ms)
    .bind(record.sync.status.as_str())
    .bind(record.sync.since_ms)
    .bind(signed(record.sync.requested)?)
    .bind(record.sync.established)
    .bind(record.sync.folder_path.as_deref())
    .bind(record.sync.awaits_earlier_changes)
    .bind(record.sync.requested_since_ms)
    .execute(&mut **tx)
    .await
    .map_err(|error| match foreign_key_of(&error) {
        Some(WORKSPACE_FK) => not_found("workspace", &record.workspace_id),
        _ => sql_error("put environment workspace", error),
    })?;
    Ok(())
}

async fn insert_notice(
    tx: &mut Transaction<'_, Postgres>,
    universe_id: Uuid,
    key: &WorkspaceConnection,
    replaced: &ReplacedFiles,
    at_ms: i64,
) -> Result<(), EnvironmentRegistryError> {
    sqlx::query(
        r#"
            INSERT INTO environment_workspace_notices (
                universe_id, environment_id, workspace_id, folder_path, replaced_json, created_at_ms
            )
            SELECT universe_id, environment_id, workspace_id, COALESCE(folder_path, path), $4, $5
            FROM environment_workspaces
            WHERE universe_id = $1 AND environment_id = $2 AND workspace_id = $3
            "#,
    )
    .bind(universe_id)
    .bind(key.environment_id.as_str())
    .bind(key.workspace_id.as_str())
    .bind(json_value("encode replaced files", replaced)?)
    .bind(at_ms)
    .execute(&mut **tx)
    .await
    .map_err(|error| sql_error("store workspace notice", error))?;
    sqlx::query(
        "DELETE FROM environment_workspace_notices WHERE universe_id = $1 AND environment_id = $2 AND created_at_ms < $3",
    )
    .bind(universe_id)
    .bind(key.environment_id.as_str())
    .bind(at_ms - WORKSPACE_NOTICE_RETENTION_MS)
    .execute(&mut **tx)
    .await
    .map_err(|error| sql_error("delete old workspace notices", error))?;
    Ok(())
}

#[async_trait]
impl EnvironmentWorkspaceStore for PgStore {
    async fn put_connected_workspaces(
        &self,
        request: PutEnvironmentWorkspaces,
    ) -> Result<Vec<EnvironmentWorkspaceRecord>, EnvironmentRegistryError> {
        let universe_id = self.config.universe_id;
        let environment_id = request.environment_id.clone();
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|error| sql_error("begin environment workspaces put", error))?;
        let environment = lock_environment(&mut tx, universe_id, &environment_id).await?;
        require_connectable(&environment)?;
        let existing = list_connections(&mut *tx, universe_id, &environment_id).await?;
        let numbers = connection_numbers(&mut tx, request.workspaces.len()).await?;
        let records = request.records(&existing, &numbers)?;
        for record in &records {
            upsert_connection(&mut tx, universe_id, record).await?;
        }
        tx.commit()
            .await
            .map_err(|error| sql_error("commit environment workspaces put", error))?;
        self.environment_changed(&environment_id);
        Ok(records)
    }

    async fn list_connected_workspaces(
        &self,
        environment_id: &EnvironmentId,
    ) -> Result<Vec<EnvironmentWorkspaceRecord>, EnvironmentRegistryError> {
        list_connections(&self.pool, self.config.universe_id, environment_id).await
    }

    async fn list_workspace_connections(
        &self,
        workspace_id: &VfsWorkspaceId,
    ) -> Result<Vec<EnvironmentWorkspaceRecord>, EnvironmentRegistryError> {
        let query = format!(
            "SELECT {WORKSPACE_COLUMNS} FROM environment_workspaces WHERE universe_id = $1 AND workspace_id = $2 ORDER BY environment_id COLLATE \"C\""
        );
        let rows = sqlx::query(sqlx::AssertSqlSafe(query))
            .bind(self.config.universe_id)
            .bind(workspace_id.as_str())
            .fetch_all(&self.pool)
            .await
            .map_err(|error| sql_error("list the environments of a workspace", error))?;
        Ok(decode_rows(
            &rows,
            connection_from_row,
            "environment workspace",
        ))
    }

    async fn connections_in_use(
        &self,
        connections: &[u64],
    ) -> Result<BTreeSet<u64>, EnvironmentRegistryError> {
        let numbers = connections
            .iter()
            .copied()
            .map(signed)
            .collect::<Result<Vec<_>, _>>()?;
        // The numbers are unique in the deployment, and say nothing about whose they are.
        let used: Vec<i64> = sqlx::query_scalar(
            "SELECT connection FROM environment_workspaces WHERE connection = ANY($1)",
        )
        .bind(&numbers)
        .fetch_all(&self.pool)
        .await
        .map_err(|error| sql_error("look up workspace connections", error))?;
        used.into_iter().map(unsigned).collect()
    }

    async fn set_disconnecting(
        &self,
        connection: &WorkspaceConnection,
        within: Option<Duration>,
    ) -> Result<EnvironmentWorkspaceRecord, EnvironmentRegistryError> {
        let query = format!(
            r#"
            UPDATE environment_workspaces SET
                disconnect_by_ms = {NOW_MS} + $5,
                requested = requested + ($5 IS NOT NULL)::int,
                requested_since_ms = {REQUESTED_SINCE},
                save_requested = CASE WHEN $5 IS NULL THEN save_requested ELSE requested + 1 END
            WHERE {THIS_CONNECTION} RETURNING {WORKSPACE_COLUMNS}
            "#
        );
        let row = bind_connection(sqlx::query(sqlx::AssertSqlSafe(query)), self, connection)?
            .bind(within.map(duration_ms))
            .fetch_optional(&self.pool)
            .await
            .map_err(|error| sql_error("mark workspace as disconnecting", error))?
            .ok_or_else(|| connection_not_found(connection))?;
        self.sync_changed(&connection.environment_id);
        connection_from_row(&row)
    }

    async fn remove_connected_workspace(
        &self,
        connection: &WorkspaceConnection,
        only_if_disconnecting: bool,
    ) -> Result<bool, EnvironmentRegistryError> {
        let query = format!(
            "DELETE FROM environment_workspaces WHERE {THIS_CONNECTION} AND (disconnect_by_ms > {NOW_MS} OR NOT $5)"
        );
        let query = bind_connection(sqlx::query(sqlx::AssertSqlSafe(query)), self, connection)?
            .bind(only_if_disconnecting);
        self.change_syncs(&connection.environment_id, "disconnect workspace", query)
            .await
    }

    async fn read_command_folders(
        &self,
        environment_id: &EnvironmentId,
        session_id: Option<&SessionId>,
    ) -> Result<CommandFolders, EnvironmentRegistryError> {
        // Without a connected workspace, this is one look at an index.
        let query = format!(
            r#"
            SELECT w.workspace_id, w.connection, w.access, COALESCE(w.folder_path, w.path) AS path,
                   w.status, w.message, w.outdated_since_ms, w.synced_state, w.synced_revision,
                   w.requested, w.completed, w.failed, w.failed_revision, w.away, w.may_lose_work,
                   CASE WHEN w.requested > GREATEST(w.completed, w.failed)
                        THEN {NOW_MS} - w.requested_since_ms END AS request_age_ms,
                   v.revision AS head_revision,
                   (SELECT max(n.notice_id) FROM environment_workspace_notices n
                    WHERE n.universe_id = $1 AND n.environment_id = $2) AS last_notice,
                   l.heard_notice_id AS heard_notice,
                   COALESCE(l.told_where_to_look, false) AS told_where_to_look
            FROM environment_workspaces w
            JOIN vfs_workspaces v USING (universe_id, workspace_id)
            LEFT JOIN environment_workspace_listeners l
                ON l.universe_id = $1 AND l.environment_id = $2 AND l.session_id = $3
            WHERE w.universe_id = $1 AND w.environment_id = $2
            ORDER BY w.workspace_id COLLATE "C"
            "#
        );
        let rows = sqlx::query(sqlx::AssertSqlSafe(query))
            .bind(self.config.universe_id)
            .bind(environment_id.as_str())
            .bind(session_id.map(SessionId::as_str))
            .fetch_all(&self.pool)
            .await
            .map_err(|error| sql_error("read the folders of a command", error))?;
        let Some(first) = rows.first() else {
            return Ok(CommandFolders::default());
        };
        Ok(CommandFolders {
            last_notice: optional_unsigned(first, "last_notice")?.unwrap_or_default(),
            heard_notice: optional_unsigned(first, "heard_notice")?,
            told_where_to_look: flag(first, "told_where_to_look")?,
            folders: rows
                .iter()
                .map(command_folder_from_row)
                .collect::<Result<_, _>>()?,
        })
    }

    async fn hear_notices(
        &self,
        environment_id: &EnvironmentId,
        session_id: &SessionId,
        heard: Option<u64>,
        through: u64,
        told_where_to_look: bool,
    ) -> Result<Vec<WorkspaceNotice>, EnvironmentRegistryError> {
        let universe_id = self.config.universe_id;
        sqlx::query(
            r#"
            INSERT INTO environment_workspace_listeners (
                universe_id, environment_id, session_id, heard_notice_id, told_where_to_look
            )
            SELECT $1, $2, $3, $4, $5
            WHERE EXISTS (SELECT 1 FROM sessions WHERE universe_id = $1 AND session_id = $3)
            ON CONFLICT (universe_id, environment_id, session_id) DO UPDATE SET
                heard_notice_id = GREATEST(
                    environment_workspace_listeners.heard_notice_id, EXCLUDED.heard_notice_id),
                told_where_to_look = environment_workspace_listeners.told_where_to_look
                    OR EXCLUDED.told_where_to_look
            "#,
        )
        .bind(universe_id)
        .bind(environment_id.as_str())
        .bind(session_id.as_str())
        .bind(signed(through)?)
        .bind(told_where_to_look)
        .execute(&self.pool)
        .await
        .map_err(|error| sql_error("remember heard workspace notices", error))?;
        let Some(heard) = heard.filter(|heard| *heard < through) else {
            return Ok(Vec::new());
        };
        let rows = sqlx::query(
            r#"
            SELECT notice_id, workspace_id, folder_path, replaced_json, created_at_ms
            FROM environment_workspace_notices
            WHERE universe_id = $1 AND environment_id = $2 AND notice_id > $3 AND notice_id <= $4
            ORDER BY notice_id
            "#,
        )
        .bind(universe_id)
        .bind(environment_id.as_str())
        .bind(signed(heard)?)
        .bind(signed(through)?)
        .fetch_all(&self.pool)
        .await
        .map_err(|error| sql_error("read workspace notices", error))?;
        Ok(decode_rows(&rows, notice_from_row, "workspace notice"))
    }

    async fn list_notices(
        &self,
        environment_id: &EnvironmentId,
    ) -> Result<Vec<WorkspaceNotice>, EnvironmentRegistryError> {
        let query = format!(
            r#"
            SELECT notice_id, workspace_id, folder_path, replaced_json, created_at_ms
            FROM environment_workspace_notices
            WHERE universe_id = $1 AND environment_id = $2 AND created_at_ms > {NOW_MS} - $3
            ORDER BY notice_id DESC LIMIT $4
            "#
        );
        let rows = sqlx::query(sqlx::AssertSqlSafe(query))
            .bind(self.config.universe_id)
            .bind(environment_id.as_str())
            .bind(WORKSPACE_NOTICE_RETENTION_MS)
            .bind(MAX_LISTED_NOTICES)
            .fetch_all(&self.pool)
            .await
            .map_err(|error| sql_error("list workspace notices", error))?;
        Ok(decode_rows(&rows, notice_from_row, "workspace notice"))
    }

    async fn request_sync(
        &self,
        environment_id: &EnvironmentId,
        workspace_ids: &[VfsWorkspaceId],
        need: SyncNeed,
    ) -> Result<BTreeMap<VfsWorkspaceId, u64>, EnvironmentRegistryError> {
        let ids: Vec<&str> = workspace_ids.iter().map(VfsWorkspaceId::as_str).collect();
        let query = format!(
            r#"
            UPDATE environment_workspaces SET
                requested = requested + 1,
                requested_since_ms = {REQUESTED_SINCE},
                save_requested = CASE WHEN $4 THEN requested + 1 ELSE save_requested END
            WHERE universe_id = $1 AND environment_id = $2 AND workspace_id = ANY($3)
            RETURNING workspace_id, requested
            "#
        );
        let rows = sqlx::query(sqlx::AssertSqlSafe(query))
            .bind(self.config.universe_id)
            .bind(environment_id.as_str())
            .bind(&ids)
            .bind(need == SyncNeed::Save)
            .fetch_all(&self.pool)
            .await
            .map_err(|error| sql_error("request a workspace sync", error))?;
        self.sync_changed(environment_id);
        rows.iter()
            .map(|row| {
                Ok((
                    parse_id(row, "workspace_id", VfsWorkspaceId::try_new)?,
                    unsigned(scalar(row, "requested")?)?,
                ))
            })
            .collect()
    }

    async fn begin_sync(
        &self,
        connection: &WorkspaceConnection,
        owner: Uuid,
    ) -> Result<Option<EnvironmentWorkspaceRecord>, EnvironmentRegistryError> {
        let query = format!(
            r#"
            UPDATE environment_workspaces SET epoch = epoch + 1, away = false
            WHERE {THIS_CONNECTION}
              AND EXISTS (SELECT 1 FROM environment_sync_leases
                          WHERE universe_id = $1 AND environment_id = $2 AND owner = $5
                            AND expires_at_ms > {NOW_MS})
            RETURNING {WORKSPACE_COLUMNS}
            "#
        );
        bind_connection(sqlx::query(sqlx::AssertSqlSafe(query)), self, connection)?
            .bind(owner)
            .fetch_optional(&self.pool)
            .await
            .map_err(|error| sql_error("begin a workspace sync", error))?
            .as_ref()
            .map(connection_from_row)
            .transpose()
    }

    async fn establish_folder(
        &self,
        connection: &WorkspaceConnection,
        epoch: u64,
        folder_path: &str,
    ) -> Result<bool, EnvironmentRegistryError> {
        let query = format!(
            "UPDATE environment_workspaces SET established = true, folder_path = $6 WHERE {THIS_CONNECTION} AND epoch = $5"
        );
        let query = bind_connection(sqlx::query(sqlx::AssertSqlSafe(query)), self, connection)?
            .bind(signed(epoch)?)
            .bind(folder_path);
        self.change_syncs(&connection.environment_id, "establish a folder", query)
            .await
    }

    async fn forget_synced(
        &self,
        connection: &WorkspaceConnection,
        epoch: u64,
        at_ms: i64,
    ) -> Result<bool, EnvironmentRegistryError> {
        let query = format!(
            r#"
            UPDATE environment_workspaces SET
                since_ms = CASE WHEN status = 'syncing' THEN since_ms ELSE $6 END,
                message = CASE WHEN status = 'syncing' THEN message ELSE NULL END,
                status = 'syncing',
                synced_state = NULL, synced_revision = NULL, synced_digest = NULL,
                left_behind_json = '[]', refused_json = '[]', may_lose_work = false,
                failed_revision = NULL
            WHERE {THIS_CONNECTION} AND epoch = $5
            "#
        );
        let query = bind_connection(sqlx::query(sqlx::AssertSqlSafe(query)), self, connection)?
            .bind(signed(epoch)?)
            .bind(at_ms);
        self.change_syncs(
            &connection.environment_id,
            "forget the state of a folder",
            query,
        )
        .await
    }

    async fn advance_sync(
        &self,
        connection: &WorkspaceConnection,
        epoch: u64,
        at_ms: i64,
    ) -> Result<bool, EnvironmentRegistryError> {
        let query = format!(
            r#"
            UPDATE environment_workspaces SET
                since_ms = CASE WHEN status = 'syncing' THEN since_ms ELSE $6 END,
                message = CASE WHEN status = 'syncing' THEN message ELSE NULL END,
                status = 'syncing'
            WHERE {THIS_CONNECTION} AND epoch = $5
            "#
        );
        let query = bind_connection(sqlx::query(sqlx::AssertSqlSafe(query)), self, connection)?
            .bind(signed(epoch)?)
            .bind(at_ms);
        self.change_syncs(
            &connection.environment_id,
            "advance a workspace sync",
            query,
        )
        .await
    }

    async fn commit_sync(
        &self,
        connection: &WorkspaceConnection,
        epoch: u64,
        owner: Uuid,
        commit: CommitWorkspace,
    ) -> Result<Option<VfsWorkspaceRecord>, VfsCatalogError> {
        commit.validate()?;
        let store_error = |error: EnvironmentRegistryError| VfsCatalogError::Store {
            message: error.to_string(),
        };
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|error| catalog_sql_error("begin the commit of a sync", error))?;
        // Both rows stay as they are until the commit, so the next sync and the
        // next owner see its result.
        let query = format!(
            r#"
            SELECT 1 FROM environment_workspaces w
            JOIN environment_sync_leases l USING (universe_id, environment_id)
            WHERE universe_id = $1 AND environment_id = $2 AND w.workspace_id = $3
              AND w.connection = $4 AND w.epoch = $5
              AND l.owner = $6 AND l.expires_at_ms > {NOW_MS}
            FOR SHARE
            "#
        );
        let current = sqlx::query(sqlx::AssertSqlSafe(query))
            .bind(self.config.universe_id)
            .bind(connection.environment_id.as_str())
            .bind(connection.workspace_id.as_str())
            .bind(signed(connection.connection).map_err(store_error)?)
            .bind(signed(epoch).map_err(store_error)?)
            .bind(owner)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|error| catalog_sql_error("check the lease of a sync", error))?;
        if current.is_none() {
            return Ok(None);
        }
        self.commit_revisions(tx, commit).await.map(Some)
    }

    async fn finish_sync(
        &self,
        request: FinishWorkspaceSync,
    ) -> Result<bool, EnvironmentRegistryError> {
        let key = request.key();
        let synced_digest = crate::shared::sha256_hex(&request.synced.snapshot_ref)
            .map_err(|error| store_message(error.to_string()))?
            .to_owned();
        let (status, message) = request.state();
        let query = format!(
            r#"
            UPDATE environment_workspaces SET
                since_ms = CASE WHEN status = $14 THEN since_ms ELSE $13 END,
                status = $14, message = $15,
                outdated_since_ms = CASE WHEN $16 THEN COALESCE(outdated_since_ms, $13) END,
                established = true, awaits_earlier_changes = false, folder_path = $6, synced_state = $7, synced_revision = $8,
                synced_digest = $9, left_behind_json = $10, refused_json = $11,
                completed = CASE WHEN $17 THEN GREATEST(completed, $12) ELSE completed END,
                failed = CASE WHEN $17 THEN failed ELSE GREATEST(failed, $12) END,
                requested_since_ms = CASE WHEN $12 > GREATEST(completed, failed) THEN $13
                    ELSE requested_since_ms END,
                synced_at_ms = $13, failed_revision = NULL, away = false, may_lose_work = $18
            WHERE {THIS_CONNECTION} AND epoch = $5
            "#
        );
        let query = bind_connection(sqlx::query(sqlx::AssertSqlSafe(query)), self, &key)?
            .bind(signed(request.epoch)?)
            .bind(&request.folder_path)
            .bind(signed(request.synced.state)?)
            .bind(signed(request.synced.revision)?)
            .bind(synced_digest)
            .bind(json_value(
                "encode what stays behind",
                &request.left_behind,
            )?)
            .bind(json_value("encode refused changes", &request.refused)?)
            .bind(signed(request.answers)?)
            .bind(request.at_ms)
            .bind(status.as_str())
            .bind(message)
            .bind(request.is_incomplete())
            .bind(request.all_saved)
            .bind(request.may_lose_work());
        self.record_sync(
            "finish a workspace sync",
            &key,
            query,
            &request.replaced,
            request.at_ms,
        )
        .await
    }

    async fn fail_sync(
        &self,
        request: FailWorkspaceSync,
    ) -> Result<bool, EnvironmentRegistryError> {
        let key = request.key();
        let query = format!(
            r#"
            UPDATE environment_workspaces SET
                since_ms = CASE WHEN status = $6 THEN since_ms ELSE $10 END,
                status = $6, message = $7, failed = GREATEST(failed, $8), failed_revision = $9,
                away = false,
                requested_since_ms = CASE WHEN $8 > GREATEST(completed, failed) THEN $10
                    ELSE requested_since_ms END,
                outdated_since_ms = COALESCE(outdated_since_ms, $10)
            WHERE {THIS_CONNECTION} AND epoch = $5
            "#
        );
        let query = bind_connection(sqlx::query(sqlx::AssertSqlSafe(query)), self, &key)?
            .bind(signed(request.epoch)?)
            .bind(request.status.as_str())
            .bind(clean_state_message(&request.message))
            .bind(signed(request.answers)?)
            .bind(request.revision.map(signed).transpose()?)
            .bind(request.at_ms);
        self.record_sync(
            "fail a workspace sync",
            &key,
            query,
            &request.replaced,
            request.at_ms,
        )
        .await
    }

    async fn suspend_syncs(
        &self,
        environment_id: &EnvironmentId,
        owner: Uuid,
        status: WorkspaceSyncStatus,
        message: &str,
        answer_requests: bool,
        at_ms: i64,
    ) -> Result<(), EnvironmentRegistryError> {
        let query = format!(
            r#"
            UPDATE environment_workspaces SET
                since_ms = CASE WHEN status = $4 THEN since_ms ELSE $7 END,
                status = $4, message = $5,
                failed = CASE WHEN $6 THEN GREATEST(failed, requested) ELSE failed END,
                outdated_since_ms = COALESCE(outdated_since_ms, $7), failed_revision = NULL, away = true
            WHERE universe_id = $1 AND environment_id = $2
              AND EXISTS (SELECT 1 FROM environment_sync_leases
                          WHERE universe_id = $1 AND environment_id = $2 AND owner = $3
                            AND expires_at_ms > {NOW_MS})
              AND (status <> $4 OR message IS DISTINCT FROM $5 OR outdated_since_ms IS NULL
                   OR failed_revision IS NOT NULL OR NOT away OR ($6 AND failed < requested))
            "#
        );
        let query = sqlx::query(sqlx::AssertSqlSafe(query))
            .bind(self.config.universe_id)
            .bind(environment_id.as_str())
            .bind(owner)
            .bind(status.as_str())
            .bind(clean_state_message(message))
            .bind(answer_requests)
            .bind(at_ms);
        self.change_syncs(environment_id, "suspend workspace syncs", query)
            .await
            .map(drop)
    }
}

impl PgStore {
    async fn record_sync(
        &self,
        action: &str,
        key: &WorkspaceConnection,
        query: sqlx::query::Query<'_, Postgres, sqlx::postgres::PgArguments>,
        replaced: &[ReplacedWorkspaceFile],
        at_ms: i64,
    ) -> Result<bool, EnvironmentRegistryError> {
        let replaced = ReplacedFiles::of(replaced);
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|error| sql_error(action, error))?;
        if replaced.is_some() {
            // Sessions remember the highest number that they have heard, so notices
            // have to become visible in the order of their numbers.
            sqlx::query(
                "SELECT 1 FROM environments WHERE universe_id = $1 AND environment_id = $2 FOR NO KEY UPDATE",
            )
            .bind(self.config.universe_id)
            .bind(key.environment_id.as_str())
            .execute(&mut *tx)
            .await
            .map_err(|error| sql_error(action, error))?;
        }
        let recorded = query
            .execute(&mut *tx)
            .await
            .map_err(|error| sql_error(action, error))?
            .rows_affected()
            > 0;
        if !recorded {
            return Ok(false);
        }
        if let Some(replaced) = &replaced {
            insert_notice(&mut tx, self.config.universe_id, key, replaced, at_ms).await?;
        }
        tx.commit()
            .await
            .map_err(|error| sql_error(action, error))?;
        self.sync_changed(&key.environment_id);
        Ok(true)
    }
}

/// A machine whose folders nobody syncs.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct UnsyncedMachine {
    pub universe_id: Uuid,
    pub environment_id: EnvironmentId,
}

/// Open environments of the whole deployment with connected workspaces and without
/// a valid lease.
pub async fn list_unsynced_machines(
    pool: &PgPool,
    limit: u32,
) -> Result<Vec<UnsyncedMachine>, EnvironmentRegistryError> {
    let query = format!(
        r#"
        SELECT e.universe_id, e.environment_id
        FROM environments e
        WHERE e.state = 'open'
          AND EXISTS (SELECT 1 FROM environment_workspaces w
                      WHERE w.universe_id = e.universe_id AND w.environment_id = e.environment_id)
          AND NOT EXISTS (SELECT 1 FROM environment_sync_leases l
                          WHERE l.universe_id = e.universe_id AND l.environment_id = e.environment_id
                            AND l.expires_at_ms > {NOW_MS})
        LIMIT $1
        "#
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(query))
        .bind(i64::from(limit))
        .fetch_all(pool)
        .await
        .map_err(|error| sql_error("list machines to sync", error))?;
    rows.iter().map(machine_from_row).collect()
}

/// Take the lease of a machine. False if somebody else has it.
pub async fn acquire_sync_lease(
    pool: &PgPool,
    machine: &UnsyncedMachine,
    owner: Uuid,
    lease: Duration,
) -> Result<bool, EnvironmentRegistryError> {
    let query = format!(
        r#"
        INSERT INTO environment_sync_leases (universe_id, environment_id, owner, expires_at_ms)
        SELECT universe_id, environment_id, $3, {NOW_MS} + $4
        FROM environments WHERE universe_id = $1 AND environment_id = $2
        ON CONFLICT (universe_id, environment_id) DO UPDATE SET
            owner = EXCLUDED.owner, expires_at_ms = EXCLUDED.expires_at_ms
        WHERE environment_sync_leases.expires_at_ms <= {NOW_MS}
           OR environment_sync_leases.owner = EXCLUDED.owner
        "#
    );
    let result = sqlx::query(sqlx::AssertSqlSafe(query))
        .bind(machine.universe_id)
        .bind(machine.environment_id.as_str())
        .bind(owner)
        .bind(duration_ms(lease))
        .execute(pool)
        .await
        .map_err(|error| sql_error("acquire a sync lease", error))?;
    Ok(result.rows_affected() > 0)
}

/// Extend all leases of `owner` that have not expired, and return them. A lease
/// that is missing in the answer is lost.
pub async fn renew_sync_leases(
    pool: &PgPool,
    owner: Uuid,
    lease: Duration,
) -> Result<Vec<UnsyncedMachine>, EnvironmentRegistryError> {
    let query = format!(
        r#"
        UPDATE environment_sync_leases SET expires_at_ms = {NOW_MS} + $2
        WHERE owner = $1 AND expires_at_ms > {NOW_MS}
        RETURNING universe_id, environment_id
        "#
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(query))
        .bind(owner)
        .bind(duration_ms(lease))
        .fetch_all(pool)
        .await
        .map_err(|error| sql_error("renew sync leases", error))?;
    rows.iter().map(machine_from_row).collect()
}

pub async fn release_sync_lease(
    pool: &PgPool,
    machine: &UnsyncedMachine,
    owner: Uuid,
) -> Result<(), EnvironmentRegistryError> {
    sqlx::query(
        "DELETE FROM environment_sync_leases WHERE universe_id = $1 AND environment_id = $2 AND owner = $3",
    )
    .bind(machine.universe_id)
    .bind(machine.environment_id.as_str())
    .bind(owner)
    .execute(pool)
    .await
    .map_err(|error| sql_error("release a sync lease", error))?;
    Ok(())
}

fn duration_ms(duration: Duration) -> i64 {
    i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
}

fn machine_from_row(row: &PgRow) -> Result<UnsyncedMachine, EnvironmentRegistryError> {
    Ok(UnsyncedMachine {
        universe_id: row
            .try_get("universe_id")
            .map_err(|error| sql_error("decode universe id", error))?,
        environment_id: parse_id(row, "environment_id", EnvironmentId::try_new)?,
    })
}

/// Bind `$1` to `$4` of [`THIS_CONNECTION`].
fn bind_connection<'q>(
    query: sqlx::query::Query<'q, Postgres, sqlx::postgres::PgArguments>,
    store: &PgStore,
    connection: &WorkspaceConnection,
) -> Result<sqlx::query::Query<'q, Postgres, sqlx::postgres::PgArguments>, EnvironmentRegistryError>
{
    Ok(query
        .bind(store.config.universe_id)
        .bind(connection.environment_id.to_string())
        .bind(connection.workspace_id.to_string())
        .bind(signed(connection.connection)?))
}

async fn list_connections(
    executor: impl sqlx::PgExecutor<'_>,
    universe_id: Uuid,
    environment_id: &EnvironmentId,
) -> Result<Vec<EnvironmentWorkspaceRecord>, EnvironmentRegistryError> {
    let query = format!(
        "SELECT {WORKSPACE_COLUMNS} FROM environment_workspaces WHERE universe_id = $1 AND environment_id = $2 ORDER BY workspace_id COLLATE \"C\""
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(query))
        .bind(universe_id)
        .bind(environment_id.as_str())
        .fetch_all(executor)
        .await
        .map_err(|error| sql_error("list environment workspaces", error))?;
    // One that is left out would be disconnected on the machine.
    rows.iter().map(connection_from_row).collect()
}

fn connection_from_row(
    row: &PgRow,
) -> Result<EnvironmentWorkspaceRecord, EnvironmentRegistryError> {
    let synced = match optional_string(row, "synced_digest")? {
        None => None,
        Some(digest) => Some(WorkspaceSynced {
            state: unsigned(required_i64(row, "synced_state")?)?,
            revision: unsigned(required_i64(row, "synced_revision")?)?,
            snapshot_ref: BlobRef::parse(format!("sha256:{digest}"))
                .map_err(|error| store_message(format!("decode synced_digest: {error}")))?,
        }),
    };
    Ok(EnvironmentWorkspaceRecord {
        environment_id: parse_id(row, "environment_id", EnvironmentId::try_new)?,
        workspace_id: parse_id(row, "workspace_id", VfsWorkspaceId::try_new)?,
        connection: unsigned(scalar(row, "connection")?)?,
        path: parse_id(row, "path", |path| parse_folder_path(&path))?,
        access: access_from_row(row)?,
        description: optional_string(row, "description")?,
        patterns: row
            .try_get("patterns")
            .map_err(|error| sql_error("decode patterns", error))?,
        limits: json_column(row, "limits_json")?,
        metadata: json_column(row, "metadata_json")?,
        disconnect_by_ms: optional_i64(row, "disconnect_by_ms")?,
        created_at_ms: scalar(row, "created_at_ms")?,
        updated_at_ms: scalar(row, "updated_at_ms")?,
        sync: WorkspaceSyncState {
            status: status_from_row(row)?,
            message: optional_string(row, "message")?,
            since_ms: scalar(row, "since_ms")?,
            outdated_since_ms: optional_i64(row, "outdated_since_ms")?,
            epoch: unsigned(scalar(row, "epoch")?)?,
            established: flag(row, "established")?,
            folder_path: optional_string(row, "folder_path")?,
            synced,
            synced_at_ms: optional_i64(row, "synced_at_ms")?,
            left_behind: json_column(row, "left_behind_json")?,
            refused: json_column(row, "refused_json")?,
            awaits_earlier_changes: flag(row, "awaits_earlier_changes")?,
            requested: unsigned(scalar(row, "requested")?)?,
            save_requested: unsigned(scalar(row, "save_requested")?)?,
            completed: unsigned(scalar(row, "completed")?)?,
            failed: unsigned(scalar(row, "failed")?)?,
            failed_revision: optional_unsigned(row, "failed_revision")?,
            requested_since_ms: scalar(row, "requested_since_ms")?,
            away: flag(row, "away")?,
        },
    })
}

fn command_folder_from_row(row: &PgRow) -> Result<CommandFolder, EnvironmentRegistryError> {
    Ok(CommandFolder {
        workspace_id: parse_id(row, "workspace_id", VfsWorkspaceId::try_new)?,
        connection: unsigned(scalar(row, "connection")?)?,
        access: access_from_row(row)?,
        path: column(row, "path")?,
        status: status_from_row(row)?,
        message: optional_string(row, "message")?,
        outdated_since_ms: optional_i64(row, "outdated_since_ms")?,
        synced: optional_unsigned(row, "synced_state")?
            .zip(optional_unsigned(row, "synced_revision")?),
        head_revision: unsigned(scalar(row, "head_revision")?)?,
        requested: unsigned(scalar(row, "requested")?)?,
        completed: unsigned(scalar(row, "completed")?)?,
        failed: unsigned(scalar(row, "failed")?)?,
        failed_revision: optional_unsigned(row, "failed_revision")?,
        away: flag(row, "away")?,
        may_lose_work: flag(row, "may_lose_work")?,
        request_age: optional_i64(row, "request_age_ms")?
            .map(|age| Duration::from_millis(age.max(0).unsigned_abs())),
    })
}

fn notice_from_row(row: &PgRow) -> Result<WorkspaceNotice, EnvironmentRegistryError> {
    Ok(WorkspaceNotice {
        id: unsigned(scalar(row, "notice_id")?)?,
        workspace_id: parse_id(row, "workspace_id", VfsWorkspaceId::try_new)?,
        folder_path: column(row, "folder_path")?,
        replaced: json_column(row, "replaced_json")?,
        at_ms: scalar(row, "created_at_ms")?,
    })
}

fn status_from_row(row: &PgRow) -> Result<WorkspaceSyncStatus, EnvironmentRegistryError> {
    let status = column(row, "status")?;
    WorkspaceSyncStatus::parse(&status)
        .ok_or_else(|| store_message(format!("unknown workspace status: {status}")))
}

fn access_from_row(row: &PgRow) -> Result<FolderAccess, EnvironmentRegistryError> {
    match column(row, "access")?.as_str() {
        "read" => Ok(FolderAccess::Read),
        "edit" => Ok(FolderAccess::Edit),
        other => Err(store_message(format!("unknown workspace access: {other}"))),
    }
}

fn access_str(access: FolderAccess) -> &'static str {
    match access {
        FolderAccess::Read => "read",
        FolderAccess::Edit => "edit",
    }
}

fn flag(row: &PgRow, name: &str) -> Result<bool, EnvironmentRegistryError> {
    row.try_get(name)
        .map_err(|error| sql_error(&format!("decode {name}"), error))
}

fn optional_unsigned(row: &PgRow, name: &str) -> Result<Option<u64>, EnvironmentRegistryError> {
    optional_i64(row, name)?.map(unsigned).transpose()
}

fn unsigned(value: i64) -> Result<u64, EnvironmentRegistryError> {
    u64::try_from(value).map_err(|_| store_message("a stored count is negative"))
}

fn signed(value: u64) -> Result<i64, EnvironmentRegistryError> {
    i64::try_from(value).map_err(|_| invalid_error("a count is out of range"))
}

fn count_i64(count: usize) -> i64 {
    i64::try_from(count).unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stored_words_match_the_schema() {
        let schema = include_str!("../../migrations/022_environment_workspaces.sql");
        for status in [
            WorkspaceSyncStatus::Syncing,
            WorkspaceSyncStatus::UpToDate,
            WorkspaceSyncStatus::Waiting,
            WorkspaceSyncStatus::Stopped,
        ] {
            assert!(schema.contains(&format!("'{}'", status.as_str())));
            assert_eq!(WorkspaceSyncStatus::parse(status.as_str()), Some(status));
        }
        for access in [FolderAccess::Read, FolderAccess::Edit] {
            assert!(schema.contains(&format!("'{}'", access_str(access))));
        }
        assert!(crate::migrations::migrated_constraint_exists(WORKSPACE_FK));
    }
}
