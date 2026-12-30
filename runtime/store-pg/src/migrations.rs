//! Embedded, immutable PostgreSQL schema migrations.
//!
//! Production processes verify this ledger at startup. Only the explicit
//! `lightspeed-runtime migrate` command applies migrations.

use std::collections::BTreeMap;

use sha2::{Digest as _, Sha256};
use sqlx::{Acquire as _, Executor as _, PgPool, Postgres, Transaction};

use crate::{
    BOTS_SCHEMA_SQL, CORE_SCHEMA_SQL, CREDENTIAL_NAMES_SCHEMA_SQL, CREDENTIAL_VAULTS_SCHEMA_SQL,
    CREDENTIALS_SCHEMA_SQL, ENVIRONMENT_SCHEMA_SQL, ENVIRONMENT_VARIABLES_AND_NETWORK_SCHEMA_SQL,
    MCP_SCHEMA_SQL, PROFILE_SCHEMA_SQL, PgStoreError, VFS_SCHEMA_SQL,
};

/// Serializes every Lightspeed schema inspection and migration in a database.
const MIGRATION_ADVISORY_LOCK_ID: i64 = 0x4c53_5047_4d49_4752;

/// Relations owned by the embedded migrations. Their presence without a
/// migration ledger is evidence of a pre-ledger Lightspeed database, not an
/// empty schema that can safely receive the initial migration.
const LIGHTSPEED_TABLES: &[&str] = &[
    "agent_profile_revisions",
    "agent_profiles",
    "bot_events",
    "bot_sessions",
    "bot_triggers",
    "bots",
    "cas_blob_edges",
    "cas_blobs",
    "cas_bot_event_roots",
    "cas_session_roots",
    "cas_sweep_cursors",
    "credentials",
    "credentials_clients",
    "credentials_provider_headers",
    "credentials_providers",
    "credentials_secrets",
    "credentials_universe_vaults",
    "credentials_vaults",
    "environment_destinations",
    "environment_provider_bindings",
    "environment_providers",
    "environment_registration_key_secrets",
    "environment_registration_keys",
    "environment_sync_leases",
    "environment_variables",
    "environment_workspace_listeners",
    "environment_workspace_notices",
    "environment_workspaces",
    "environments",
    "mcp_server_headers",
    "mcp_servers",
    "resource_handles",
    "runtime_instances",
    "session_assignments",
    "session_checkpoints",
    "session_configs",
    "session_draft_attempts",
    "session_draft_blocks",
    "session_draft_items",
    "session_events",
    "session_external_import_blocks",
    "session_external_import_items",
    "session_external_imports",
    "session_summary",
    "sessions",
    "universe_model_defaults",
    "universes",
    "universes_deleted",
    "vfs_snapshots",
    "vfs_workspace_revisions",
    "vfs_workspaces",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EmbeddedMigration {
    pub version: i64,
    pub name: &'static str,
    pub sql: &'static str,
}

pub const MIGRATIONS: &[EmbeddedMigration] = &[
    EmbeddedMigration {
        version: 1,
        name: "initial_core",
        sql: CORE_SCHEMA_SQL,
    },
    EmbeddedMigration {
        version: 2,
        name: "vfs",
        sql: VFS_SCHEMA_SQL,
    },
    EmbeddedMigration {
        version: 3,
        name: "credentials",
        sql: CREDENTIALS_SCHEMA_SQL,
    },
    EmbeddedMigration {
        version: 4,
        name: "mcp",
        sql: MCP_SCHEMA_SQL,
    },
    EmbeddedMigration {
        version: 5,
        name: "environments",
        sql: ENVIRONMENT_SCHEMA_SQL,
    },
    EmbeddedMigration {
        version: 6,
        name: "agent_profiles",
        sql: PROFILE_SCHEMA_SQL,
    },
    EmbeddedMigration {
        version: 7,
        name: "bots",
        sql: BOTS_SCHEMA_SQL,
    },
    EmbeddedMigration {
        version: 8,
        name: "external_sessions",
        sql: include_str!("../migrations/008_external_sessions.sql"),
    },
    EmbeddedMigration {
        version: 9,
        name: "session_drafts",
        sql: include_str!("../migrations/009_session_drafts.sql"),
    },
    EmbeddedMigration {
        version: 10,
        name: "session_subagent_delegations",
        sql: include_str!("../migrations/010_session_subagent_delegations.sql"),
    },
    EmbeddedMigration {
        version: 11,
        name: "credential_vaults",
        sql: CREDENTIAL_VAULTS_SCHEMA_SQL,
    },
    EmbeddedMigration {
        version: 12,
        name: "credential_names",
        sql: CREDENTIAL_NAMES_SCHEMA_SQL,
    },
    EmbeddedMigration {
        version: 13,
        name: "remove_credential_flows",
        sql: include_str!("../migrations/013_remove_credential_flows.sql"),
    },
    EmbeddedMigration {
        version: 14,
        name: "environment_ingress_access",
        sql: include_str!("../migrations/014_environment_ingress_access.sql"),
    },
    EmbeddedMigration {
        version: 15,
        name: "application_route_index",
        sql: include_str!("../migrations/015_application_route_index.sql"),
    },
    EmbeddedMigration {
        version: 16,
        name: "explicit_provider_bindings",
        sql: include_str!("../migrations/016_explicit_provider_bindings.sql"),
    },
    EmbeddedMigration {
        version: 17,
        name: "native_submission_receipts",
        sql: include_str!("../migrations/017_native_submission_receipts.sql"),
    },
    EmbeddedMigration {
        version: 18,
        name: "session_display_name_source",
        sql: include_str!("../migrations/018_session_display_name_source.sql"),
    },
    EmbeddedMigration {
        version: 19,
        name: "environment_variables_and_network",
        sql: ENVIRONMENT_VARIABLES_AND_NETWORK_SCHEMA_SQL,
    },
    EmbeddedMigration {
        version: 20,
        name: "commands_replace_jobs",
        sql: include_str!("../migrations/020_commands_replace_jobs.sql"),
    },
    EmbeddedMigration {
        version: 21,
        name: "workspace_revisions",
        sql: include_str!("../migrations/021_workspace_revisions.sql"),
    },
    EmbeddedMigration {
        version: 22,
        name: "environment_workspaces",
        sql: include_str!("../migrations/022_environment_workspaces.sql"),
    },
    EmbeddedMigration {
        version: 23,
        name: "blob_indexes",
        sql: include_str!("../migrations/023_blob_indexes.sql"),
    },
    EmbeddedMigration {
        version: 24,
        name: "drop_command_polls",
        sql: include_str!("../migrations/024_drop_command_polls.sql"),
    },
    EmbeddedMigration {
        version: 25,
        name: "daemon_os",
        sql: include_str!("../migrations/025_daemon_os.sql"),
    },
    EmbeddedMigration {
        version: 26,
        name: "agent_profile_revisions",
        sql: include_str!("../migrations/026_agent_profile_revisions.sql"),
    },
    EmbeddedMigration {
        version: 27,
        name: "session_configs",
        sql: include_str!("../migrations/027_session_configs.sql"),
    },
    EmbeddedMigration {
        version: 28,
        name: "session_assignments",
        sql: include_str!("../migrations/028_session_assignments.sql"),
    },
    EmbeddedMigration {
        version: 29,
        name: "agent_settings",
        sql: include_str!("../migrations/029_agent_settings.sql"),
    },
    EmbeddedMigration {
        version: 30,
        name: "resource_handles",
        sql: include_str!("../migrations/030_resource_handles.sql"),
    },
];

pub const REQUIRED_SCHEMA_REVISION: i64 = 30;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SchemaStatus {
    pub current_revision: i64,
    pub required_revision: i64,
    pub pending: Vec<i64>,
}

impl SchemaStatus {
    pub fn is_current(&self) -> bool {
        self.pending.is_empty() && self.current_revision == self.required_revision
    }
}

pub async fn migrate(pool: &PgPool) -> Result<SchemaStatus, PgStoreError> {
    with_migration_lock(pool, |connection| {
        Box::pin(async move {
            if !ledger_exists(connection).await? {
                reject_unledgered_schema(connection).await?;
                ensure_ledger(connection).await?;
            }
            let applied = read_ledger(connection).await?;
            if applied.is_empty() {
                reject_unledgered_schema(connection).await?;
            }
            validate_applied(&applied)?;

            for migration in MIGRATIONS {
                if applied.contains_key(&migration.version) {
                    continue;
                }
                apply_one(connection, migration).await?;
            }

            status_with_ledger(connection).await
        })
    })
    .await
}

pub async fn schema_status(pool: &PgPool) -> Result<SchemaStatus, PgStoreError> {
    with_migration_lock(pool, |connection| {
        Box::pin(async move {
            if !ledger_exists(connection).await? {
                reject_unledgered_schema(connection).await?;
                return Ok(SchemaStatus {
                    current_revision: 0,
                    required_revision: REQUIRED_SCHEMA_REVISION,
                    pending: MIGRATIONS
                        .iter()
                        .map(|migration| migration.version)
                        .collect(),
                });
            }
            if read_ledger(connection).await?.is_empty() {
                reject_unledgered_schema(connection).await?;
            }
            status_with_ledger(connection).await
        })
    })
    .await
}

pub async fn verify_schema(pool: &PgPool) -> Result<SchemaStatus, PgStoreError> {
    let status = schema_status(pool).await?;
    if status.is_current() {
        Ok(status)
    } else {
        Err(PgStoreError::MigrationRequired {
            current_revision: status.current_revision,
            required_revision: status.required_revision,
        })
    }
}

type LockedFuture<'a> = std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<SchemaStatus, PgStoreError>> + Send + 'a>,
>;

async fn with_migration_lock<F>(pool: &PgPool, operation: F) -> Result<SchemaStatus, PgStoreError>
where
    F: for<'a> FnOnce(&'a mut sqlx::PgConnection) -> LockedFuture<'a>,
{
    let mut connection = pool.acquire().await?;
    sqlx::query("SELECT pg_advisory_lock($1)")
        .bind(MIGRATION_ADVISORY_LOCK_ID)
        .execute(&mut *connection)
        .await?;

    let result = operation(&mut connection).await;
    let unlock_result = sqlx::query("SELECT pg_advisory_unlock($1)")
        .bind(MIGRATION_ADVISORY_LOCK_ID)
        .execute(&mut *connection)
        .await;
    match (result, unlock_result) {
        (Err(error), _) => Err(error),
        (Ok(_), Err(error)) => Err(error.into()),
        (Ok(status), Ok(_)) => Ok(status),
    }
}

async fn ledger_exists(connection: &mut sqlx::PgConnection) -> Result<bool, PgStoreError> {
    let exists: bool = sqlx::query_scalar(
        "SELECT to_regclass(current_schema() || '.schema_migrations') IS NOT NULL",
    )
    .fetch_one(connection)
    .await?;
    Ok(exists)
}

async fn reject_unledgered_schema(connection: &mut sqlx::PgConnection) -> Result<(), PgStoreError> {
    let names: Vec<String> = LIGHTSPEED_TABLES
        .iter()
        .map(|name| (*name).to_owned())
        .collect();
    let relations: Vec<String> = sqlx::query_scalar(
        r#"
        SELECT relation.relname
        FROM pg_catalog.pg_class AS relation
        JOIN pg_catalog.pg_namespace AS namespace
          ON namespace.oid = relation.relnamespace
        WHERE namespace.nspname = current_schema()
          AND relation.relkind IN ('r', 'p')
          AND relation.relname = ANY($1::text[])
        ORDER BY relation.relname
        "#,
    )
    .bind(names)
    .fetch_all(connection)
    .await?;
    if relations.is_empty() {
        Ok(())
    } else {
        Err(PgStoreError::UnledgeredSchema { relations })
    }
}

async fn ensure_ledger(connection: &mut sqlx::PgConnection) -> Result<(), PgStoreError> {
    connection
        .execute(
            r#"
            CREATE TABLE IF NOT EXISTS schema_migrations (
                version bigint PRIMARY KEY,
                name text NOT NULL,
                checksum text NOT NULL,
                applied_at timestamptz NOT NULL DEFAULT now(),
                CONSTRAINT schema_migrations_version_positive CHECK (version > 0),
                CONSTRAINT schema_migrations_name_present CHECK (name <> ''),
                CONSTRAINT schema_migrations_checksum_sha256
                    CHECK (checksum ~ '^[0-9a-f]{64}$')
            )
            "#,
        )
        .await?;
    Ok(())
}

async fn read_ledger(
    connection: &mut sqlx::PgConnection,
) -> Result<BTreeMap<i64, (String, String)>, PgStoreError> {
    let rows: Vec<(i64, String, String)> =
        sqlx::query_as("SELECT version, name, checksum FROM schema_migrations ORDER BY version")
            .fetch_all(connection)
            .await?;
    Ok(rows
        .into_iter()
        .map(|(version, name, checksum)| (version, (name, checksum)))
        .collect())
}

fn validate_applied(applied: &BTreeMap<i64, (String, String)>) -> Result<(), PgStoreError> {
    if let Some(highest) = applied.keys().next_back().copied() {
        for version in 1..=highest {
            if !applied.contains_key(&version) {
                return Err(PgStoreError::MigrationLedgerGap {
                    missing_version: version,
                });
            }
        }
    }
    for (&version, (actual_name, actual_checksum)) in applied {
        let Some(expected) = MIGRATIONS
            .iter()
            .find(|migration| migration.version == version)
        else {
            return Err(PgStoreError::SchemaTooNew {
                current_revision: version,
                required_revision: REQUIRED_SCHEMA_REVISION,
            });
        };
        if actual_name != expected.name {
            return Err(PgStoreError::MigrationNameChanged {
                version,
                expected: expected.name,
                actual: actual_name.clone(),
            });
        }
        let expected_checksum = checksum(expected.sql);
        if actual_checksum != &expected_checksum {
            return Err(PgStoreError::MigrationChecksumChanged {
                version,
                name: expected.name,
                expected: expected_checksum,
                actual: actual_checksum.clone(),
            });
        }
    }
    Ok(())
}

async fn status_with_ledger(
    connection: &mut sqlx::PgConnection,
) -> Result<SchemaStatus, PgStoreError> {
    let applied = read_ledger(connection).await?;
    validate_applied(&applied)?;
    let current_revision = applied.keys().next_back().copied().unwrap_or(0);
    let pending = MIGRATIONS
        .iter()
        .filter(|migration| !applied.contains_key(&migration.version))
        .map(|migration| migration.version)
        .collect();
    Ok(SchemaStatus {
        current_revision,
        required_revision: REQUIRED_SCHEMA_REVISION,
        pending,
    })
}

async fn apply_one(
    connection: &mut sqlx::PgConnection,
    migration: &EmbeddedMigration,
) -> Result<(), PgStoreError> {
    let mut transaction: Transaction<'_, Postgres> = connection.begin().await?;
    transaction.execute(migration.sql).await?;
    sqlx::query("INSERT INTO schema_migrations (version, name, checksum) VALUES ($1, $2, $3)")
        .bind(migration.version)
        .bind(migration.name)
        .bind(checksum(migration.sql))
        .execute(&mut *transaction)
        .await?;
    transaction.commit().await?;
    Ok(())
}

fn checksum(sql: &str) -> String {
    hex::encode(Sha256::digest(sql.as_bytes()))
}

/// Whether the migrations, applied in order, leave a constraint named
/// `name`: one declared or added under that name, or renamed to it, and not
/// dropped or renamed away since. Code that maps errors by constraint name
/// checks its names against this.
#[cfg(test)]
pub(crate) fn migrated_constraint_exists(name: &str) -> bool {
    let tokens: Vec<&str> = MIGRATIONS
        .iter()
        .flat_map(|migration| migration.sql.lines())
        .map(|line| line.split_once("--").map_or(line, |(code, _)| code))
        .flat_map(str::split_whitespace)
        .map(|token| token.trim_end_matches([',', ';']))
        .collect();
    let mut exists = false;
    for (index, window) in tokens.windows(2).enumerate() {
        if window[0] != "CONSTRAINT" {
            continue;
        }
        let before = index.checked_sub(1).map(|index| tokens[index]);
        let renamed_to = (tokens.get(index + 2) == Some(&"TO"))
            .then(|| tokens.get(index + 3).copied())
            .flatten();
        match before {
            Some("DROP") if window[1] == name => exists = false,
            Some("RENAME") => {
                if window[1] == name {
                    exists = false;
                }
                if renamed_to == Some(name) {
                    exists = true;
                }
            }
            _ if window[1] == name => exists = true,
            _ => {}
        }
    }
    exists
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    #[test]
    fn constraints_follow_their_renames() {
        // Declared in a table, renamed by a later migration.
        assert!(!migrated_constraint_exists(
            "credentials_grants_status_known"
        ));
        assert!(migrated_constraint_exists("credentials_status_known"));
        // Added by one migration, renamed by a later one across lines.
        assert!(!migrated_constraint_exists(
            "credentials_provider_headers_secret_names_require_grant"
        ));
        assert!(migrated_constraint_exists(
            "credentials_provider_headers_secret_names_require_credential"
        ));
        // Dropped and added again under the same name.
        assert!(migrated_constraint_exists(
            "environment_variables_source_kind_known"
        ));
        assert!(!migrated_constraint_exists(
            "environment_credentials_source_kind_known"
        ));
        // Dropped for good.
        assert!(!migrated_constraint_exists(
            "environment_credentials_universe_id_grant_id_fkey"
        ));
        assert!(!migrated_constraint_exists("no_such_constraint"));
    }

    #[test]
    fn embedded_migrations_are_contiguous_and_revision_matches() {
        let versions: Vec<_> = MIGRATIONS
            .iter()
            .map(|migration| migration.version)
            .collect();
        assert_eq!(versions, (1..=REQUIRED_SCHEMA_REVISION).collect::<Vec<_>>());
        assert!(MIGRATIONS.iter().all(|migration| !migration.sql.is_empty()));
        assert!(
            MIGRATIONS
                .iter()
                .all(|migration| checksum(migration.sql).len() == 64)
        );
        assert!(LIGHTSPEED_TABLES.windows(2).all(|pair| pair[0] < pair[1]));
        // Follow table declarations in migration order, including any future
        // removal or replacement of a relation.
        let mut migrated_tables = BTreeSet::new();
        for line in MIGRATIONS
            .iter()
            .flat_map(|migration| migration.sql.lines())
            .map(str::trim)
        {
            if let Some(name) = line
                .strip_prefix("DROP TABLE IF EXISTS ")
                .or_else(|| line.strip_prefix("DROP TABLE "))
            {
                migrated_tables.remove(name.trim_end_matches(';'));
            } else if let Some((old_name, new_name)) = line
                .strip_prefix("ALTER TABLE ")
                .and_then(|line| line.strip_suffix(';'))
                .and_then(|line| line.split_once(" RENAME TO "))
            {
                migrated_tables.remove(old_name);
                migrated_tables.insert(new_name.to_owned());
            } else if let Some(name) = line
                .strip_prefix("CREATE TABLE IF NOT EXISTS ")
                .or_else(|| line.strip_prefix("CREATE TABLE "))
            {
                migrated_tables.insert(name.trim_end_matches(" (").to_owned());
            }
        }
        assert_eq!(
            migrated_tables,
            LIGHTSPEED_TABLES
                .iter()
                .map(|name| (*name).to_owned())
                .collect()
        );
    }

    #[test]
    fn changed_checksum_is_rejected() {
        let migration = MIGRATIONS[0];
        let applied = BTreeMap::from([(
            migration.version,
            (migration.name.to_owned(), "0".repeat(64)),
        )]);
        assert!(matches!(
            validate_applied(&applied),
            Err(PgStoreError::MigrationChecksumChanged { version: 1, .. })
        ));
    }

    #[test]
    fn ledger_gap_is_rejected() {
        let migration = MIGRATIONS[1];
        let applied = BTreeMap::from([(
            migration.version,
            (migration.name.to_owned(), checksum(migration.sql)),
        )]);
        assert!(matches!(
            validate_applied(&applied),
            Err(PgStoreError::MigrationLedgerGap { missing_version: 1 })
        ));
    }
}
