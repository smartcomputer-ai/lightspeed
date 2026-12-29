// Formatted SQL uses internal schema fragments; request values use bind parameters.
use async_trait::async_trait;
use harness::BlobRef;
use sqlx::Row;

use crate::{PgStore, shared::sha256_hex};

use ::vfs::{
    CommitWorkspace, CreateVfsWorkspaceRecord, NewRevision, RevisionKind, VfsCatalogError,
    VfsSnapshotRecord, VfsSnapshotSource, VfsSnapshotStore, VfsTotals, VfsWorkspaceId,
    VfsWorkspaceRecord, VfsWorkspaceRevision, VfsWorkspaceStore,
};

const WORKSPACE_COLUMNS: &str = r#"
    workspace_id,
    display_name,
    base_snapshot_digest,
    head_snapshot_digest,
    head_files,
    head_bytes,
    revision,
    created_at_ms,
    updated_at_ms
"#;

const REVISION_COLUMNS: &str = "revision, snapshot_digest, files, bytes, created_at_ms, kind, \
                                author_json, source_revision";

#[async_trait]
impl VfsSnapshotStore for PgStore {
    async fn record_snapshot(&self, record: VfsSnapshotRecord) -> Result<(), VfsCatalogError> {
        self.require_active_universe()
            .await
            .map_err(|error| catalog_store_error("ensure universe", error))?;
        let source_json =
            serde_json::to_value(&record.source).map_err(|error| VfsCatalogError::Store {
                message: format!("serialize vfs snapshot source: {error}"),
            })?;
        sqlx::query(
            r#"
            INSERT INTO vfs_snapshots (
                universe_id,
                digest,
                source_json,
                display_name,
                created_at_ms
            )
            VALUES ($1, $2, $3, $4, $5)
            ON CONFLICT (universe_id, digest) DO UPDATE
            SET
                source_json = EXCLUDED.source_json,
                display_name = EXCLUDED.display_name,
                created_at_ms = EXCLUDED.created_at_ms
            "#,
        )
        .bind(self.config.universe_id)
        .bind(catalog_digest(&record.snapshot_ref)?)
        .bind(source_json)
        .bind(record.display_name.as_deref())
        .bind(nonnegative_i64(record.created_at_ms, "created_at_ms")?)
        .execute(&self.pool)
        .await
        .map_err(|error| catalog_sql_error("record vfs snapshot", error))?;
        Ok(())
    }

    async fn read_snapshot(
        &self,
        snapshot_ref: &BlobRef,
    ) -> Result<VfsSnapshotRecord, VfsCatalogError> {
        let row = sqlx::query(
            r#"
            SELECT digest, source_json, display_name, created_at_ms
            FROM vfs_snapshots
            WHERE universe_id = $1 AND digest = $2
            "#,
        )
        .bind(self.config.universe_id)
        .bind(catalog_digest(snapshot_ref)?)
        .fetch_optional(&self.pool)
        .await
        .map_err(|error| catalog_sql_error("read vfs snapshot", error))?;

        let Some(row) = row else {
            return Err(VfsCatalogError::NotFound {
                kind: "snapshot",
                id: snapshot_ref.to_string(),
            });
        };
        snapshot_record_from_row(&row)
    }
}

impl PgStore {
    /// Add the revisions of a commit and end `tx`, which may have checked more.
    pub(crate) async fn commit_revisions(
        &self,
        mut tx: sqlx::Transaction<'_, sqlx::Postgres>,
        request: CommitWorkspace,
    ) -> Result<VfsWorkspaceRecord, VfsCatalogError> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            r#"
            SELECT {WORKSPACE_COLUMNS}
            FROM vfs_workspaces
            WHERE universe_id = $1 AND workspace_id = $2
            FOR UPDATE
            "#
        )))
        .bind(self.config.universe_id)
        .bind(request.workspace_id.as_str())
        .fetch_optional(&mut *tx)
        .await
        .map_err(|error| catalog_sql_error("read vfs workspace for update", error))?;

        let Some(row) = row else {
            return Err(VfsCatalogError::NotFound {
                kind: "workspace",
                id: request.workspace_id.to_string(),
            });
        };
        let current = workspace_record_from_row(&row)?;
        if let Some(expected_revision) = request.expected_revision
            && current.revision != expected_revision
        {
            return Err(VfsCatalogError::RevisionConflict {
                workspace_id: request.workspace_id,
                expected_revision,
                actual_revision: current.revision,
            });
        }
        let revisions = request.new_revisions(&current.head_snapshot_ref);
        if revisions.is_empty() && request.display_name.is_none() {
            return Ok(current);
        }
        if !revisions.is_empty() {
            // The head has a row, unless a runtime from before them moved it.
            sqlx::query(
                "INSERT INTO vfs_workspace_revisions (
                     universe_id, workspace_id, revision, snapshot_digest, files, bytes,
                     created_at_ms, kind, author_json
                 )
                 SELECT universe_id, workspace_id, revision, head_snapshot_digest, head_files,
                        head_bytes, updated_at_ms, 'change', '{\"kind\": \"system\"}'
                 FROM vfs_workspaces WHERE universe_id = $1 AND workspace_id = $2
                 ON CONFLICT DO NOTHING",
            )
            .bind(self.config.universe_id)
            .bind(current.workspace_id.as_str())
            .execute(&mut *tx)
            .await
            .map_err(|error| catalog_sql_error("record vfs workspace head", error))?;
        }
        let mut revision = current.revision;
        for new in &revisions {
            revision = revision
                .checked_add(1)
                .ok_or_else(|| VfsCatalogError::Store {
                    message: format!(
                        "vfs workspace revision overflow for {}",
                        current.workspace_id
                    ),
                })?;
            self.insert_revision(
                &mut tx,
                &current.workspace_id,
                revision,
                new,
                request.updated_at_ms,
            )
            .await?;
        }
        let (head_ref, head_totals) = match revisions.last() {
            Some(head) => (&head.snapshot_ref, head.totals),
            None => (&current.head_snapshot_ref, current.head_totals),
        };
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            r#"
            UPDATE vfs_workspaces
            SET
                display_name = COALESCE($3, display_name),
                head_snapshot_digest = $4,
                head_files = $5,
                head_bytes = $6,
                revision = $7,
                updated_at_ms = $8
            WHERE universe_id = $1 AND workspace_id = $2
            RETURNING {WORKSPACE_COLUMNS}
            "#
        )))
        .bind(self.config.universe_id)
        .bind(current.workspace_id.as_str())
        .bind(request.display_name.as_deref())
        .bind(catalog_digest(head_ref)?)
        .bind(u64_to_i64(head_totals.files, "head_files")?)
        .bind(u64_to_i64(head_totals.bytes, "head_bytes")?)
        .bind(u64_to_i64(revision, "revision")?)
        .bind(nonnegative_i64(request.updated_at_ms, "updated_at_ms")?)
        .fetch_one(&mut *tx)
        .await
        .map_err(|error| catalog_sql_error("advance vfs workspace head", error))?;
        tx.commit()
            .await
            .map_err(|error| catalog_sql_error("commit vfs workspace transaction", error))?;
        let workspace = workspace_record_from_row(&row)?;
        self.publish_workspace(&workspace);
        Ok(workspace)
    }
}

#[async_trait]
impl VfsWorkspaceStore for PgStore {
    async fn create_workspace(
        &self,
        record: CreateVfsWorkspaceRecord,
    ) -> Result<VfsWorkspaceRecord, VfsCatalogError> {
        self.require_active_universe()
            .await
            .map_err(|error| catalog_store_error("ensure universe", error))?;
        let base_digest = record
            .base_snapshot_ref
            .as_ref()
            .map(catalog_digest)
            .transpose()?;
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|error| catalog_sql_error("begin vfs workspace transaction", error))?;
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            r#"
            INSERT INTO vfs_workspaces (
                universe_id,
                workspace_id,
                display_name,
                base_snapshot_digest,
                head_snapshot_digest,
                head_files,
                head_bytes,
                revision,
                created_at_ms,
                updated_at_ms
            )
            VALUES ($1, $2, $3, $4, $5, $6, $7, 0, $8, $8)
            ON CONFLICT (universe_id, workspace_id) DO NOTHING
            RETURNING {WORKSPACE_COLUMNS}
            "#
        )))
        .bind(self.config.universe_id)
        .bind(record.workspace_id.as_str())
        .bind(record.display_name.as_deref())
        .bind(base_digest)
        .bind(catalog_digest(&record.head_snapshot_ref)?)
        .bind(u64_to_i64(record.head_totals.files, "head_files")?)
        .bind(u64_to_i64(record.head_totals.bytes, "head_bytes")?)
        .bind(nonnegative_i64(record.created_at_ms, "created_at_ms")?)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|error| catalog_sql_error("create vfs workspace", error))?;

        let Some(row) = row else {
            return Err(VfsCatalogError::AlreadyExists {
                kind: "workspace",
                id: record.workspace_id.to_string(),
            });
        };
        let workspace = workspace_record_from_row(&row)?;
        let first = NewRevision {
            snapshot_ref: record.head_snapshot_ref,
            totals: record.head_totals,
            kind: RevisionKind::Change,
            author: record.author,
            source_revision: None,
        };
        self.insert_revision(
            &mut tx,
            &workspace.workspace_id,
            workspace.revision,
            &first,
            workspace.created_at_ms,
        )
        .await?;
        tx.commit()
            .await
            .map_err(|error| catalog_sql_error("commit vfs workspace transaction", error))?;
        self.publish_workspace(&workspace);
        Ok(workspace)
    }

    async fn read_workspace(
        &self,
        workspace_id: &VfsWorkspaceId,
    ) -> Result<VfsWorkspaceRecord, VfsCatalogError> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            r#"
            SELECT {WORKSPACE_COLUMNS}
            FROM vfs_workspaces
            WHERE universe_id = $1 AND workspace_id = $2
            "#
        )))
        .bind(self.config.universe_id)
        .bind(workspace_id.as_str())
        .fetch_optional(&self.pool)
        .await
        .map_err(|error| catalog_sql_error("read vfs workspace", error))?;

        let Some(row) = row else {
            return Err(VfsCatalogError::NotFound {
                kind: "workspace",
                id: workspace_id.to_string(),
            });
        };
        workspace_record_from_row(&row)
    }

    async fn list_workspaces(&self) -> Result<Vec<VfsWorkspaceRecord>, VfsCatalogError> {
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            r#"
            SELECT {WORKSPACE_COLUMNS}
            FROM vfs_workspaces
            WHERE universe_id = $1
            ORDER BY updated_at_ms DESC, workspace_id
            "#
        )))
        .bind(self.config.universe_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|error| catalog_sql_error("list vfs workspaces", error))?;

        rows.iter().map(workspace_record_from_row).collect()
    }

    async fn commit_workspace(
        &self,
        request: CommitWorkspace,
    ) -> Result<VfsWorkspaceRecord, VfsCatalogError> {
        request.validate()?;
        let tx = self
            .pool
            .begin()
            .await
            .map_err(|error| catalog_sql_error("begin vfs workspace transaction", error))?;
        self.commit_revisions(tx, request).await
    }

    async fn list_revisions(
        &self,
        workspace_id: &VfsWorkspaceId,
        before: Option<u64>,
        limit: usize,
    ) -> Result<Vec<VfsWorkspaceRevision>, VfsCatalogError> {
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {REVISION_COLUMNS} FROM vfs_workspace_revisions
             WHERE universe_id = $1 AND workspace_id = $2 AND ($3::bigint IS NULL OR revision < $3)
             ORDER BY revision DESC LIMIT $4"
        )))
        .bind(self.config.universe_id)
        .bind(workspace_id.as_str())
        .bind(before.map(|before| i64::try_from(before).unwrap_or(i64::MAX)))
        .bind(i64::try_from(limit).unwrap_or(i64::MAX))
        .fetch_all(&self.pool)
        .await
        .map_err(|error| catalog_sql_error("list vfs workspace revisions", error))?;
        if rows.is_empty() {
            // Tell an unknown workspace from the end of the list.
            self.read_workspace(workspace_id).await?;
        }
        rows.iter().map(revision_from_row).collect()
    }

    async fn read_revision(
        &self,
        workspace_id: &VfsWorkspaceId,
        revision: u64,
    ) -> Result<VfsWorkspaceRevision, VfsCatalogError> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {REVISION_COLUMNS} FROM vfs_workspace_revisions
             WHERE universe_id = $1 AND workspace_id = $2 AND revision = $3"
        )))
        .bind(self.config.universe_id)
        .bind(workspace_id.as_str())
        .bind(i64::try_from(revision).unwrap_or(i64::MAX))
        .fetch_optional(&self.pool)
        .await
        .map_err(|error| catalog_sql_error("read vfs workspace revision", error))?;
        match row {
            Some(row) => revision_from_row(&row),
            None => {
                self.read_workspace(workspace_id).await?;
                Err(VfsCatalogError::NotFound {
                    kind: "workspace revision",
                    id: format!("{workspace_id} revision {revision}"),
                })
            }
        }
    }

    async fn delete_workspace(
        &self,
        workspace_id: &VfsWorkspaceId,
    ) -> Result<VfsWorkspaceRecord, VfsCatalogError> {
        self.require_active_universe()
            .await
            .map_err(|error| catalog_store_error("ensure universe", error))?;
        let deleted = sqlx::query(sqlx::AssertSqlSafe(format!(
            r#"
            DELETE FROM vfs_workspaces
            WHERE universe_id = $1 AND workspace_id = $2
            RETURNING {WORKSPACE_COLUMNS}
            "#
        )))
        .bind(self.config.universe_id)
        .bind(workspace_id.as_str())
        .fetch_optional(&self.pool)
        .await;
        let row = match deleted {
            Ok(row) => row,
            Err(error) => {
                let connected = crate::environment::constraint_of(&error)
                    == Some(crate::environment::CONNECTED_WORKSPACE_FK);
                if connected {
                    return Err(VfsCatalogError::Connected {
                        workspace_id: workspace_id.clone(),
                        environments: self.environments_of_workspace(workspace_id).await.map_err(
                            |error| catalog_sql_error("list environments of a workspace", error),
                        )?,
                    });
                }
                return Err(catalog_sql_error("delete vfs workspace", error));
            }
        };

        let Some(row) = row else {
            return Err(VfsCatalogError::NotFound {
                kind: "workspace",
                id: workspace_id.to_string(),
            });
        };
        let workspace = workspace_record_from_row(&row)?;
        self.publish_workspace(&workspace);
        Ok(workspace)
    }
}

fn snapshot_record_from_row(
    row: &sqlx::postgres::PgRow,
) -> Result<VfsSnapshotRecord, VfsCatalogError> {
    let digest: String = row
        .try_get("digest")
        .map_err(|error| catalog_sql_error("decode vfs snapshot digest", error))?;
    let source_json: serde_json::Value = row
        .try_get("source_json")
        .map_err(|error| catalog_sql_error("decode vfs snapshot source", error))?;
    let source: VfsSnapshotSource =
        serde_json::from_value(source_json).map_err(|error| VfsCatalogError::Store {
            message: format!("decode vfs snapshot source: {error}"),
        })?;
    let display_name = row
        .try_get("display_name")
        .map_err(|error| catalog_sql_error("decode vfs snapshot display name", error))?;
    let created_at_ms = row
        .try_get("created_at_ms")
        .map_err(|error| catalog_sql_error("decode vfs snapshot created_at_ms", error))?;
    Ok(VfsSnapshotRecord {
        snapshot_ref: blob_ref_from_digest(&digest)?,
        source,
        display_name,
        created_at_ms,
    })
}

fn workspace_record_from_row(
    row: &sqlx::postgres::PgRow,
) -> Result<VfsWorkspaceRecord, VfsCatalogError> {
    let workspace_id: String = row
        .try_get("workspace_id")
        .map_err(|error| catalog_sql_error("decode vfs workspace id", error))?;
    let display_name: Option<String> = row
        .try_get("display_name")
        .map_err(|error| catalog_sql_error("decode vfs workspace display name", error))?;
    let base_snapshot_digest: Option<String> = row
        .try_get("base_snapshot_digest")
        .map_err(|error| catalog_sql_error("decode vfs workspace base digest", error))?;
    let head_snapshot_digest: String = row
        .try_get("head_snapshot_digest")
        .map_err(|error| catalog_sql_error("decode vfs workspace head digest", error))?;
    let head_files: i64 = row
        .try_get("head_files")
        .map_err(|error| catalog_sql_error("decode vfs workspace head_files", error))?;
    let head_bytes: i64 = row
        .try_get("head_bytes")
        .map_err(|error| catalog_sql_error("decode vfs workspace head_bytes", error))?;
    let revision: i64 = row
        .try_get("revision")
        .map_err(|error| catalog_sql_error("decode vfs workspace revision", error))?;
    let created_at_ms = row
        .try_get("created_at_ms")
        .map_err(|error| catalog_sql_error("decode vfs workspace created_at_ms", error))?;
    let updated_at_ms = row
        .try_get("updated_at_ms")
        .map_err(|error| catalog_sql_error("decode vfs workspace updated_at_ms", error))?;
    Ok(VfsWorkspaceRecord {
        workspace_id: VfsWorkspaceId::try_new(workspace_id).map_err(|error| {
            VfsCatalogError::Store {
                message: format!("decode vfs workspace id: {error}"),
            }
        })?,
        display_name,
        base_snapshot_ref: base_snapshot_digest
            .as_deref()
            .map(blob_ref_from_digest)
            .transpose()?,
        head_snapshot_ref: blob_ref_from_digest(&head_snapshot_digest)?,
        head_totals: VfsTotals {
            files: i64_to_u64(head_files, "head_files")?,
            bytes: i64_to_u64(head_bytes, "head_bytes")?,
        },
        revision: i64_to_u64(revision, "revision")?,
        created_at_ms,
        updated_at_ms,
    })
}

fn revision_from_row(row: &sqlx::postgres::PgRow) -> Result<VfsWorkspaceRevision, VfsCatalogError> {
    let decode = |error| catalog_sql_error("decode vfs workspace revision", error);
    let kind: String = row.try_get("kind").map_err(decode)?;
    let author: serde_json::Value = row.try_get("author_json").map_err(decode)?;
    let digest: String = row.try_get("snapshot_digest").map_err(decode)?;
    let source_revision: Option<i64> = row.try_get("source_revision").map_err(decode)?;
    let number = |column: &str| {
        row.try_get::<i64, _>(column)
            .map_err(decode)
            .and_then(|value| i64_to_u64(value, column))
    };
    Ok(VfsWorkspaceRevision {
        revision: number("revision")?,
        snapshot_ref: blob_ref_from_digest(&digest)?,
        totals: VfsTotals {
            files: number("files")?,
            bytes: number("bytes")?,
        },
        created_at_ms: row.try_get("created_at_ms").map_err(decode)?,
        kind: match kind.as_str() {
            "change" => RevisionKind::Change,
            "keptVersion" => RevisionKind::KeptVersion,
            "restore" => RevisionKind::Restore,
            other => {
                return Err(VfsCatalogError::Store {
                    message: format!("unknown kind of workspace revision: {other}"),
                });
            }
        },
        author: serde_json::from_value(author).map_err(|error| VfsCatalogError::Store {
            message: format!("decode author of workspace revision: {error}"),
        })?,
        source_revision: source_revision
            .map(|source| i64_to_u64(source, "source_revision"))
            .transpose()?,
    })
}

fn catalog_digest(blob_ref: &BlobRef) -> Result<&str, VfsCatalogError> {
    sha256_hex(blob_ref).map_err(|error| VfsCatalogError::Store {
        message: error.to_string(),
    })
}

fn blob_ref_from_digest(digest: &str) -> Result<BlobRef, VfsCatalogError> {
    BlobRef::parse(format!("sha256:{digest}")).map_err(|error| VfsCatalogError::Store {
        message: format!("decode blob ref digest '{digest}': {error}"),
    })
}

fn u64_to_i64(value: u64, name: &str) -> Result<i64, VfsCatalogError> {
    i64::try_from(value).map_err(|_| VfsCatalogError::Store {
        message: format!("{name} is too large for Postgres bigint: {value}"),
    })
}

fn i64_to_u64(value: i64, name: &str) -> Result<u64, VfsCatalogError> {
    u64::try_from(value).map_err(|_| VfsCatalogError::Store {
        message: format!("{name} is negative in Postgres: {value}"),
    })
}

fn nonnegative_i64(value: i64, name: &str) -> Result<i64, VfsCatalogError> {
    if value < 0 {
        return Err(VfsCatalogError::InvalidInput {
            message: format!("{name} must be nonnegative: {value}"),
        });
    }
    Ok(value)
}

fn catalog_store_error(action: &str, error: crate::PgStoreError) -> VfsCatalogError {
    VfsCatalogError::Store {
        message: format!("{action}: {error}"),
    }
}

pub(crate) fn catalog_sql_error(action: &str, error: sqlx::Error) -> VfsCatalogError {
    VfsCatalogError::Store {
        message: format!("{action}: {error}"),
    }
}

impl PgStore {
    async fn insert_revision(
        &self,
        connection: &mut sqlx::PgConnection,
        workspace_id: &VfsWorkspaceId,
        revision: u64,
        new: &NewRevision,
        created_at_ms: i64,
    ) -> Result<(), VfsCatalogError> {
        let author = serde_json::to_value(&new.author).map_err(|error| VfsCatalogError::Store {
            message: format!("serialize author of workspace revision: {error}"),
        })?;
        sqlx::query(
            "INSERT INTO vfs_workspace_revisions (
                 universe_id, workspace_id, revision, snapshot_digest, files, bytes,
                 created_at_ms, kind, author_json, source_revision
             )
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
        )
        .bind(self.config.universe_id)
        .bind(workspace_id.as_str())
        .bind(u64_to_i64(revision, "revision")?)
        .bind(catalog_digest(&new.snapshot_ref)?)
        .bind(u64_to_i64(new.totals.files, "files")?)
        .bind(u64_to_i64(new.totals.bytes, "bytes")?)
        .bind(nonnegative_i64(created_at_ms, "created_at_ms")?)
        .bind(match new.kind {
            RevisionKind::Change => "change",
            RevisionKind::KeptVersion => "keptVersion",
            RevisionKind::Restore => "restore",
        })
        .bind(author)
        .bind(
            new.source_revision
                .map(|source| u64_to_i64(source, "source_revision"))
                .transpose()?,
        )
        .execute(connection)
        .await
        .map_err(|error| catalog_sql_error("insert vfs workspace revision", error))?;
        Ok(())
    }

    /// Delete revisions that were replaced before `cutoff_ms`. What counts is not
    /// their own age: the state that a workspace had for a year has to stay for a
    /// while when somebody changes it. The head is never deleted.
    pub async fn delete_revisions_replaced_before(
        &self,
        cutoff_ms: i64,
    ) -> Result<u64, VfsCatalogError> {
        sqlx::query(
            "DELETE FROM vfs_workspace_revisions AS old
             WHERE old.universe_id = $1 AND old.created_at_ms < $2
               AND EXISTS (
                   SELECT 1 FROM vfs_workspace_revisions AS newer
                   WHERE newer.universe_id = old.universe_id
                     AND newer.workspace_id = old.workspace_id
                     AND newer.revision > old.revision
                     AND newer.created_at_ms < $2
               )",
        )
        .bind(self.config.universe_id)
        .bind(cutoff_ms)
        .execute(&self.pool)
        .await
        .map(|deleted| deleted.rows_affected())
        .map_err(|error| catalog_sql_error("delete old vfs workspace revisions", error))
    }

    fn publish_workspace(&self, workspace: &VfsWorkspaceRecord) {
        let mut change = crate::changes::Change::new(
            self.config.universe_id,
            crate::changes::ChangeKind::Workspace,
            workspace.workspace_id.as_str(),
        );
        change.rev = Some(workspace.revision);
        self.changes.publish(change);
    }

    /// Workspace list rows for one batch of committed changes; snapshots stay immutable.
    pub async fn workspaces_by_ids(
        &self,
        ids: &[String],
    ) -> Result<Vec<VfsWorkspaceRecord>, VfsCatalogError> {
        let query = format!(
            "SELECT {WORKSPACE_COLUMNS} FROM vfs_workspaces WHERE universe_id=$1 AND workspace_id=ANY($2)"
        );
        let rows = sqlx::query(sqlx::AssertSqlSafe(query))
            .bind(self.config.universe_id)
            .bind(ids)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| catalog_sql_error("load changed workspaces", e))?;
        rows.iter().map(workspace_record_from_row).collect()
    }
}
