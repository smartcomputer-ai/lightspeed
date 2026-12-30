use std::str::FromStr as _;

use serde_json::json;
use sqlx::{
    Executor as _,
    postgres::{PgConnectOptions, PgPoolOptions},
};
use store_pg::{PgStore, PgStoreError, REQUIRED_SCHEMA_REVISION};
use uuid::Uuid;

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Postgres env"]
async fn embedded_migrations_are_locked_idempotent_and_checksum_guarded() {
    let database_url = std::env::var("LIGHTSPEED_TEST_POSTGRES_URL")
        .expect("LIGHTSPEED_TEST_POSTGRES_URL must be set; run ./dev.sh infra and source scripts/dev/env.sh");
    let admin = PgPoolOptions::new()
        .max_connections(1)
        .connect(&database_url)
        .await
        .expect("connect to live Postgres");
    let schema = format!("lightspeed_migration_test_{}", Uuid::new_v4().simple());
    admin
        .execute(sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            r#"CREATE SCHEMA "{schema}""#
        ))))
        .await
        .expect("create isolated migration schema");

    let options = PgConnectOptions::from_str(&database_url)
        .expect("parse Postgres URL")
        .options([("search_path", schema.as_str())]);
    let pool = PgPoolOptions::new()
        .max_connections(2)
        .connect_with(options)
        .await
        .expect("connect to isolated migration schema");

    let result = exercise_migrator(&pool).await;
    pool.close().await;
    admin
        .execute(sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            r#"DROP SCHEMA "{schema}" CASCADE"#
        ))))
        .await
        .expect("drop isolated migration schema");
    result.unwrap_or_else(|message| panic!("migration acceptance failed: {message}"));
}

/// A database as the migrator left it at `revision`.
async fn migrate_through(pool: &sqlx::PgPool, revision: i64) -> Result<(), String> {
    use sha2::Digest as _;

    pool.execute(
        "CREATE TABLE schema_migrations (
             version bigint PRIMARY KEY,
             name text NOT NULL,
             checksum text NOT NULL,
             applied_at timestamptz NOT NULL DEFAULT now()
         )",
    )
    .await
    .map_err(|error| error.to_string())?;
    for migration in store_pg::MIGRATIONS
        .iter()
        .filter(|migration| migration.version <= revision)
    {
        pool.execute(migration.sql)
            .await
            .map_err(|error| format!("apply migration {}: {error}", migration.version))?;
        sqlx::query("INSERT INTO schema_migrations (version, name, checksum) VALUES ($1, $2, $3)")
            .bind(migration.version)
            .bind(migration.name)
            .bind(hex::encode(sha2::Sha256::digest(migration.sql.as_bytes())))
            .execute(pool)
            .await
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}

async fn exercise_migrator(pool: &sqlx::PgPool) -> Result<(), String> {
    let before = store_pg::verify_schema(pool)
        .await
        .expect_err("empty schema must require migration");
    if !matches!(
        before,
        PgStoreError::MigrationRequired {
            current_revision: 0,
            required_revision: REQUIRED_SCHEMA_REVISION,
        }
    ) {
        return Err(format!("unexpected pre-migration error: {before}"));
    }

    sqlx::query("CREATE TABLE universes (id text PRIMARY KEY)")
        .execute(pool)
        .await
        .map_err(|error| error.to_string())?;
    let unledgered_status = store_pg::verify_schema(pool)
        .await
        .expect_err("startup verification must reject an unledgered Lightspeed schema");
    if !matches!(
        unledgered_status,
        PgStoreError::UnledgeredSchema { ref relations }
            if relations == &["universes".to_owned()]
    ) {
        return Err(format!(
            "unexpected unledgered startup error: {unledgered_status}"
        ));
    }
    let unledgered = PgStore::migrate(pool)
        .await
        .expect_err("an unledgered Lightspeed schema must not be baselined");
    if !matches!(
        unledgered,
        PgStoreError::UnledgeredSchema { ref relations }
            if relations == &["universes".to_owned()]
    ) {
        return Err(format!("unexpected unledgered-schema error: {unledgered}"));
    }
    let ledger: Option<String> =
        sqlx::query_scalar("SELECT to_regclass('schema_migrations')::text")
            .fetch_one(pool)
            .await
            .map_err(|error| error.to_string())?;
    if ledger.is_some() {
        return Err("refused migration unexpectedly created a migration ledger".to_owned());
    }
    sqlx::query("DROP TABLE universes")
        .execute(pool)
        .await
        .map_err(|error| error.to_string())?;

    // The former baseline also began at revision 1. Its ledger must not
    // qualify as an installation of the current baseline.
    pool.execute(
        "CREATE TABLE schema_migrations (version bigint, name text, checksum text);
         INSERT INTO schema_migrations VALUES (1, 'core', repeat('0', 64));",
    )
    .await
    .map_err(|error| error.to_string())?;
    let legacy = PgStore::migrate(pool)
        .await
        .expect_err("a different baseline must be refused");
    if !matches!(
        legacy,
        PgStoreError::MigrationNameChanged { version: 1, ref actual, .. } if actual == "core"
    ) {
        return Err(format!("unexpected legacy baseline error: {legacy}"));
    }
    sqlx::query("DROP TABLE schema_migrations")
        .execute(pool)
        .await
        .map_err(|error| error.to_string())?;

    let (left, right) = tokio::join!(PgStore::migrate(pool), PgStore::migrate(pool));
    left.map_err(|error| error.to_string())?;
    right.map_err(|error| error.to_string())?;

    let status = store_pg::verify_schema(pool)
        .await
        .map_err(|error| error.to_string())?;
    if status.current_revision != REQUIRED_SCHEMA_REVISION || !status.pending.is_empty() {
        return Err(format!("unexpected migrated status: {status:?}"));
    }

    // The public schema can have these same names. Every newly migrated schema
    // must still receive its own foreign keys.
    let foreign_keys: Vec<(String, bool, bool, bool)> = sqlx::query_as(
        "SELECT constraint_row.conname::text, constraint_row.condeferrable,
                constraint_row.condeferred,
                source.relnamespace = target.relnamespace
         FROM pg_constraint AS constraint_row
         JOIN pg_class AS source ON source.oid = constraint_row.conrelid
         JOIN pg_class AS target ON target.oid = constraint_row.confrelid
         WHERE source.relnamespace = current_schema()::regnamespace
           AND constraint_row.conname IN (
               'credentials_provider_headers_credential_fk',
               'credentials_universe_vaults_vault_fk',
               'environment_variables_credential_fk',
               'environment_variables_provider_fk',
               'environment_variables_vault_fk',
               'environments_registration_key_fk',
               'mcp_server_headers_credential_fk',
               'mcp_server_headers_credential_vault_fk',
               'mcp_servers_credential_fk',
               'mcp_servers_credential_vault_fk'
           )
         ORDER BY constraint_row.conname",
    )
    .fetch_all(pool)
    .await
    .map_err(|error| error.to_string())?;
    // Deferrable but checked immediately, so only a universe delete (which
    // defers its constraints) can remove credentials, vault lists and the
    // references to them, or keys and environments, in either cascade order.
    let expected_foreign_keys: Vec<(String, bool, bool, bool)> = [
        "credentials_provider_headers_credential_fk",
        "credentials_universe_vaults_vault_fk",
        "environment_variables_credential_fk",
        "environment_variables_provider_fk",
        "environment_variables_vault_fk",
        "environments_registration_key_fk",
        "mcp_server_headers_credential_fk",
        "mcp_server_headers_credential_vault_fk",
        "mcp_servers_credential_fk",
        "mcp_servers_credential_vault_fk",
    ]
    .into_iter()
    .map(|name| (name.to_owned(), true, false, true))
    .collect();
    if foreign_keys != expected_foreign_keys {
        return Err(format!(
            "missing or incorrect local foreign keys: {foreign_keys:?}"
        ));
    }

    // The credential tables reference their vault, not a universe.
    let owner_references: Vec<(String, String)> = sqlx::query_as(
        "SELECT source.relname::text, target.relname::text
         FROM pg_constraint AS constraint_row
         JOIN pg_class AS source ON source.oid = constraint_row.conrelid
         JOIN pg_class AS target ON target.oid = constraint_row.confrelid
         WHERE source.relnamespace = current_schema()::regnamespace
           AND source.relname IN (
               'credentials_secrets', 'credentials', 'credentials_clients',
               'credentials_providers'
           )
           AND target.relname IN ('universes', 'credentials_vaults')
         ORDER BY source.relname",
    )
    .fetch_all(pool)
    .await
    .map_err(|error| error.to_string())?;
    if owner_references
        != [
            "credentials",
            "credentials_clients",
            "credentials_providers",
            "credentials_secrets",
        ]
        .map(|table| (table.to_owned(), "credentials_vaults".to_owned()))
    {
        return Err(format!(
            "credential tables must reference only their vault: {owner_references:?}"
        ));
    }

    // Removing a universe removes its own vault and its vault list in one
    // cascade, even with constraints checked immediately.
    pool.execute(
        "INSERT INTO universes (universe_id, handle)
         VALUES ('00000000-0000-4000-8000-000000000002', 'vault-cascade');
         INSERT INTO credentials_vaults (vault_id, universe_id, created_at_ms, updated_at_ms)
         SELECT universe_id, universe_id, 1, 1 FROM universes WHERE handle = 'vault-cascade';
         INSERT INTO credentials_universe_vaults (universe_id, vault_id, position)
         SELECT universe_id, universe_id, 0 FROM universes WHERE handle = 'vault-cascade';
         DELETE FROM universes WHERE handle = 'vault-cascade';",
    )
    .await
    .map_err(|error| format!("delete universe with its own vault: {error}"))?;
    let vaults_left: i64 = sqlx::query_scalar("SELECT count(*) FROM credentials_vaults")
        .fetch_one(pool)
        .await
        .map_err(|error| error.to_string())?;
    if vaults_left != 0 {
        return Err(format!("{vaults_left} vaults outlived their universe"));
    }

    // The environment baseline's named constraints and indexes.
    let mut expected_constraints = vec![
        "environment_providers_controller_endpoint_format",
        "environment_providers_credential_all_or_none",
        "environment_providers_data_route_base_format",
        "environment_providers_display_name_not_empty",
        "environment_providers_provider_id_format",
        "environment_providers_times_valid",
        "environment_provider_bindings_times_valid",
        "environment_registration_keys_display_name_bounded",
        "environment_registration_keys_id_format",
        "environment_registration_keys_identity_mode_known",
        "environment_registration_keys_limits_positive",
        "environment_registration_keys_offline_close_persistent",
        "environment_registration_keys_times_valid",
        "environment_registration_key_secrets_hash_format",
        "environment_registration_key_secrets_prefix_not_empty",
        "environment_registration_key_secrets_times_valid",
        "environments_close_reason",
        "environments_closed_at",
        "environments_daemon_build",
        "environments_ids_format",
        "environments_json_objects",
        "environments_observation",
        "environments_registration_key_fk",
        "environments_source_fields",
        "environments_source_known",
        "environments_state_known",
        "environments_state_message_bounded",
        "environments_state_per_kind",
        "environments_times_valid",
        "environments_work_schedule",
    ];
    expected_constraints.sort_unstable();
    let constraints: Vec<String> = sqlx::query_scalar(
        "SELECT constraint_row.conname::text
         FROM pg_constraint AS constraint_row
         JOIN pg_class AS source ON source.oid = constraint_row.conrelid
         WHERE source.relnamespace = current_schema()::regnamespace
           AND source.relname IN (
               'environment_providers', 'environment_provider_bindings',
               'environment_registration_keys', 'environment_registration_key_secrets',
               'environments'
           )
           AND constraint_row.contype IN ('c', 'f')
           AND constraint_row.conname = ANY($1::text[])
         ORDER BY constraint_row.conname",
    )
    .bind(&expected_constraints)
    .fetch_all(pool)
    .await
    .map_err(|error| error.to_string())?;
    let mut constraints: Vec<&str> = constraints.iter().map(String::as_str).collect();
    constraints.sort_unstable();
    if constraints != expected_constraints {
        return Err(format!(
            "environment baseline constraints differ: {constraints:?}"
        ));
    }
    let mut expected_indexes = vec![
        "environment_registration_key_secrets_live_idx",
        "environments_daemon_public_key_idx",
        "environments_metadata_idx",
        "environments_provider_state_idx",
        "environments_provider_target_idx",
        "environments_provisioned_open_idx",
        "environments_registered_open_idx",
        "environments_registration_key_state_idx",
        "environments_request_id_idx",
        "environments_work_idx",
    ];
    expected_indexes.sort_unstable();
    let mut indexes: Vec<String> = sqlx::query_scalar(
        "SELECT indexname::text FROM pg_indexes
         WHERE schemaname = current_schema() AND indexname = ANY($1::text[])",
    )
    .bind(&expected_indexes)
    .fetch_all(pool)
    .await
    .map_err(|error| error.to_string())?;
    indexes.sort_unstable();
    if indexes != expected_indexes {
        return Err(format!("environment baseline indexes differ: {indexes:?}"));
    }
    let incarnations: Option<String> =
        sqlx::query_scalar("SELECT to_regclass('environment_incarnations')::text")
            .fetch_one(pool)
            .await
            .map_err(|error| error.to_string())?;
    if incarnations.is_some() {
        return Err("the environment baseline must not create incarnations".to_owned());
    }

    // The sweep position names a digest without holding the blob: its only
    // foreign key is to the universe, so deleting the blob leaves the row valid.
    let cursor_references: Vec<String> = sqlx::query_scalar(
        "SELECT target.relname::text
         FROM pg_constraint AS constraint_row
         JOIN pg_class AS source ON source.oid = constraint_row.conrelid
         JOIN pg_class AS target ON target.oid = constraint_row.confrelid
         WHERE source.relnamespace = current_schema()::regnamespace
           AND source.relname = 'cas_sweep_cursors'
           AND constraint_row.contype = 'f'",
    )
    .fetch_all(pool)
    .await
    .map_err(|error| error.to_string())?;
    if cursor_references != ["universes"] {
        return Err(format!(
            "the sweep cursor must reference only its universe: {cursor_references:?}"
        ));
    }

    // The universe cascade must clear checkpoint references before deleting
    // the blobs they hold. Creating cas_blobs before sessions reverses that order.
    pool.execute(
        "INSERT INTO universes (universe_id, handle)
         VALUES ('00000000-0000-4000-8000-000000000001', 'checkpoint-cascade');
         INSERT INTO sessions (universe_id, session_id, retention_root_session_id, root_session_id, created_at_ms, updated_at_ms)
         SELECT universe_id, 'session', 'session', 'session', 1, 1 FROM universes;
         INSERT INTO cas_blobs (universe_id, digest, byte_len, storage_kind, inline_bytes, created_at_ms, touched_at_ms)
         SELECT universe_id, repeat('a', 64), 0, 'inline', ''::bytea, 1, 1 FROM universes;
         INSERT INTO session_checkpoints (universe_id, session_id, through_seq, format_version, state_digest, byte_len, created_at_ms)
         SELECT universe_id, 'session', 1, 1, digest, 0, 1 FROM cas_blobs;
         DELETE FROM universes WHERE handle = 'checkpoint-cascade';",
    )
    .await
    .map_err(|error| format!("delete universe with a session checkpoint: {error}"))?;

    let rows: Vec<(i64, String, String)> =
        sqlx::query_as("SELECT version, name, checksum FROM schema_migrations ORDER BY version")
            .fetch_all(pool)
            .await
            .map_err(|error| error.to_string())?;
    if rows.len() != REQUIRED_SCHEMA_REVISION as usize
        || rows
            .iter()
            .enumerate()
            .any(|(index, (version, name, checksum))| {
                *version != index as i64 + 1 || name.is_empty() || checksum.len() != 64
            })
    {
        return Err(format!("unexpected migration ledger: {rows:?}"));
    }

    sqlx::query("UPDATE schema_migrations SET checksum = repeat('0', 64) WHERE version = 1")
        .execute(pool)
        .await
        .map_err(|error| error.to_string())?;
    let tampered = store_pg::schema_status(pool)
        .await
        .expect_err("changed checksum must be rejected");
    if !matches!(
        tampered,
        PgStoreError::MigrationChecksumChanged { version: 1, .. }
    ) {
        return Err(format!("unexpected checksum error: {tampered}"));
    }
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Postgres env"]
async fn existing_credentials_move_into_their_universes_own_vaults() {
    let database_url = std::env::var("LIGHTSPEED_TEST_POSTGRES_URL")
        .expect("LIGHTSPEED_TEST_POSTGRES_URL must be set; run ./dev.sh infra and source scripts/dev/env.sh");
    let admin = PgPoolOptions::new()
        .max_connections(1)
        .connect(&database_url)
        .await
        .expect("connect to live Postgres");
    let schema = format!("lightspeed_vault_backfill_test_{}", Uuid::new_v4().simple());
    admin
        .execute(sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            r#"CREATE SCHEMA "{schema}""#
        ))))
        .await
        .expect("create isolated migration schema");
    let options = PgConnectOptions::from_str(&database_url)
        .expect("parse Postgres URL")
        .options([("search_path", schema.as_str())]);
    let pool = PgPoolOptions::new()
        .max_connections(2)
        .connect_with(options)
        .await
        .expect("connect to isolated migration schema");

    let result = exercise_vault_backfill(&pool).await;
    pool.close().await;
    admin
        .execute(sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            r#"DROP SCHEMA "{schema}" CASCADE"#
        ))))
        .await
        .expect("drop isolated migration schema");
    result.unwrap_or_else(|message| panic!("vault backfill failed: {message}"));
}

/// The last schema revision before credential vaults.
const REVISION_BEFORE_VAULTS: i64 = 10;

async fn exercise_vault_backfill(pool: &sqlx::PgPool) -> Result<(), String> {
    use aes_gcm::aead::{Aead as _, KeyInit as _, Payload};
    use credentials::{SecretId, SecretStore as _};
    use environments::EnvironmentVariableStore as _;
    use mcp::{McpRegistryStore as _, McpServerId};
    // A database at the revision before vaults, as the migrator left it.
    migrate_through(pool, REVISION_BEFORE_VAULTS).await?;

    let universe_id = Uuid::new_v4();
    let deleting_id = Uuid::new_v4();
    let key = [7u8; 32];
    let nonce = [3u8; 12];
    let aad = format!("{universe_id}/authsec_token/static_token");
    let ciphertext = aes_gcm::Aes256Gcm::new_from_slice(&key)
        .expect("32-byte key")
        .encrypt(
            &nonce.into(),
            Payload {
                msg: b"tracker-token",
                aad: aad.as_bytes(),
            },
        )
        .expect("seal secret");
    let created_by = serde_json::to_value(api::Attribution::Local).expect("attribution");

    sqlx::query(
        "INSERT INTO universes (universe_id, handle, created_at_ms) VALUES ($1, 'backfill', 5)",
    )
    .bind(universe_id)
    .execute(pool)
    .await
    .map_err(|error| format!("seed universe: {error}"))?;
    // A universe being deleted still owns credentials until it is gone.
    sqlx::query(
        "INSERT INTO universes (universe_id, handle, deleting_at_ms, deletion_json) VALUES ($1, 'backfill-deleting', 9, '{}')",
    )
    .bind(deleting_id)
    .execute(pool)
    .await
    .map_err(|error| format!("seed deleting universe: {error}"))?;
    for owner in [universe_id, deleting_id] {
        sqlx::query(
            "INSERT INTO credentials_secrets (universe_id, secret_id, secret_kind, key_id, nonce, ciphertext, created_at_ms, updated_at_ms)
             VALUES ($1, 'authsec_token', 'static_token', 'local-v1', $2, $3, 1, 1)",
        )
        .bind(owner)
        .bind(nonce.as_slice())
        .bind(&ciphertext)
        .execute(pool)
        .await
        .map_err(|error| format!("seed secret: {error}"))?;
    }
    pool.execute(sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO credentials_grants (universe_id, grant_id, provider_id, provider_kind, created_by, audience, access_token_secret_id, exposure, created_at_ms, updated_at_ms)
         VALUES ('{universe_id}', 'authgrant_token', 'static', 'static_token', '{created_by}', 'https://tracker.example.com', 'authsec_token', 'retrievable', 1, 1);
         INSERT INTO credentials_providers (universe_id, provider_id, provider_kind, config_json, credential_secret_id, created_at_ms, updated_at_ms)
         VALUES ('{universe_id}', 'model:openai', 'model_api_key', '{{\"type\":\"model_api_key\"}}', 'authsec_token', 1, 1);
         INSERT INTO mcp_servers (universe_id, server_id, server_url, default_server_label, auth_policy, auth_grant_id, revision, created_at_ms, updated_at_ms)
         VALUES ('{universe_id}', 'tracker', 'https://tracker.example.com/mcp', 'tracker', 'required_bearer', 'authgrant_token', 1, 1, 1);
         INSERT INTO mcp_server_headers (universe_id, server_id, name, grant_id)
         VALUES ('{universe_id}', 'tracker', 'x-api-key', 'authgrant_token');
         INSERT INTO mcp_server_headers (universe_id, server_id, name, literal_value)
         VALUES ('{universe_id}', 'tracker', 'x-title', 'Lightspeed');
         INSERT INTO environments (universe_id, environment_id, source_kind, state, state_changed_at_ms, request_id, daemon_endpoint, created_at_ms, updated_at_ms)
         VALUES ('{universe_id}', 'e1', 'external', 'open', 1, 'request-1', 'ws://127.0.0.1:1', 1, 1);
         INSERT INTO environment_credentials (universe_id, environment_id, env_name, source_kind, grant_id, created_at_ms, updated_at_ms)
         VALUES ('{universe_id}', 'e1', 'TOKEN', 'auth_grant', 'authgrant_token', 1, 1);
         INSERT INTO environment_credentials (universe_id, environment_id, env_name, source_kind, auth_provider_id, created_at_ms, updated_at_ms)
         VALUES ('{universe_id}', 'e1', 'OPENAI_API_KEY', 'auth_provider_credential', 'model:openai', 1, 1);"
    ))))
    .await
    .map_err(|error| format!("seed credential references: {error}"))?;

    PgStore::migrate(pool)
        .await
        .map_err(|error| format!("migrate to the vault revision: {error}"))?;
    let status = store_pg::verify_schema(pool)
        .await
        .map_err(|error| error.to_string())?;
    if status.current_revision != REQUIRED_SCHEMA_REVISION {
        return Err(format!("unexpected migrated status: {status:?}"));
    }

    // Every universe, the deleting one included, owns a vault with its id,
    // first in its list.
    let vaults: Vec<(Uuid, Option<Uuid>, Option<String>, i64)> = sqlx::query_as(
        "SELECT vault_id, universe_id, handle, created_at_ms FROM credentials_vaults ORDER BY created_at_ms",
    )
    .fetch_all(pool)
    .await
    .map_err(|error| error.to_string())?;
    let mut expected_vaults = vec![(universe_id, Some(universe_id), None, 5)];
    let deleting_created: i64 =
        sqlx::query_scalar("SELECT created_at_ms FROM universes WHERE universe_id = $1")
            .bind(deleting_id)
            .fetch_one(pool)
            .await
            .map_err(|error| error.to_string())?;
    expected_vaults.push((deleting_id, Some(deleting_id), None, deleting_created));
    expected_vaults.sort_by_key(|vault| vault.3);
    if vaults != expected_vaults {
        return Err(format!("unexpected own vaults: {vaults:?}"));
    }
    for owner in [universe_id, deleting_id] {
        let list = store_pg::read_universe_vaults(pool, owner)
            .await
            .map_err(|error| error.to_string())?;
        if list.len() != 1 || list[0].vault_id != owner || list[0].position != 0 || !list[0].own {
            return Err(format!("unexpected vault list of {owner}: {list:?}"));
        }
    }

    // The references name the universe's own vault.
    let (server_vault, header_vaults, binding_vaults): (Option<Uuid>, Vec<Option<Uuid>>, Vec<Uuid>) = (
        sqlx::query_scalar("SELECT credential_vault_id FROM mcp_servers WHERE universe_id = $1")
            .bind(universe_id)
            .fetch_one(pool)
            .await
            .map_err(|error| error.to_string())?,
        sqlx::query_scalar(
            "SELECT credential_vault_id FROM mcp_server_headers WHERE universe_id = $1 ORDER BY name",
        )
        .bind(universe_id)
        .fetch_all(pool)
        .await
        .map_err(|error| error.to_string())?,
        sqlx::query_scalar(
            "SELECT vault_id FROM environment_variables WHERE universe_id = $1 ORDER BY name",
        )
        .bind(universe_id)
        .fetch_all(pool)
        .await
        .map_err(|error| error.to_string())?,
    );
    if server_vault != Some(universe_id)
        || header_vaults != [Some(universe_id), None]
        || binding_vaults != [universe_id, universe_id]
    {
        return Err(format!(
            "unexpected reference vaults: {server_vault:?} {header_vaults:?} {binding_vaults:?}"
        ));
    }

    // A value sealed before vaults existed still opens, and the stores read
    // the references with their vault.
    let store = PgStore::new(
        pool.clone(),
        store_pg::PgStoreConfig::new(universe_id)
            .with_secrets_master_key(store_pg::SecretsMasterKey::from_bytes(key)),
    );
    let (_, value) = store
        .read_secret(&SecretId::new("authsec_token"))
        .await
        .map_err(|error| format!("open a value sealed before vaults: {error}"))?;
    if value.expose() != "tracker-token" {
        return Err("the sealed value changed".to_owned());
    }
    let provider = credentials::CredentialProviderStore::read_credential_provider(
        &store,
        &credentials::CredentialProviderId::new("model:openai"),
    )
    .await
    .map_err(|error| error.to_string())?;
    if !provider.bindable {
        return Err("an existing provider must stay bindable".to_owned());
    }
    let server = store
        .read_server(&McpServerId::new("tracker"))
        .await
        .map_err(|error| error.to_string())?;
    if server.credential_vault_id != Some(universe_id)
        || server.headers["x-api-key"].vault_id() != Some(universe_id)
    {
        return Err(format!("unexpected MCP server vaults: {server:?}"));
    }
    let variables = store
        .list_variables(&environments::EnvironmentId::new("e1"))
        .await
        .map_err(|error| error.to_string())?;
    if variables.len() != 2
        || variables
            .iter()
            .any(|variable| variable.source.vault_id() != Some(universe_id))
    {
        return Err(format!("unexpected variables: {variables:?}"));
    }
    if store_pg::find_credential_vault(pool, universe_id, "authgrant_token")
        .await
        .map_err(|error| error.to_string())?
        != Some(universe_id)
    {
        return Err("the credential must be found in the universe's own vault".to_owned());
    }
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Postgres env"]
async fn stored_credential_references_take_the_credential_names() {
    let database_url = std::env::var("LIGHTSPEED_TEST_POSTGRES_URL")
        .expect("LIGHTSPEED_TEST_POSTGRES_URL must be set; run ./dev.sh infra and source scripts/dev/env.sh");
    let admin = PgPoolOptions::new()
        .max_connections(1)
        .connect(&database_url)
        .await
        .expect("connect to live Postgres");
    let schema = format!(
        "lightspeed_credential_names_test_{}",
        Uuid::new_v4().simple()
    );
    admin
        .execute(sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            r#"CREATE SCHEMA "{schema}""#
        ))))
        .await
        .expect("create isolated migration schema");
    let options = PgConnectOptions::from_str(&database_url)
        .expect("parse Postgres URL")
        .options([("search_path", schema.as_str())]);
    let pool = PgPoolOptions::new()
        .max_connections(2)
        .connect_with(options)
        .await
        .expect("connect to isolated migration schema");

    let result = exercise_credential_names(&pool).await;
    pool.close().await;
    admin
        .execute(sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            r#"DROP SCHEMA "{schema}" CASCADE"#
        ))))
        .await
        .expect("drop isolated migration schema");
    result.unwrap_or_else(|message| panic!("credential renaming failed: {message}"));
}

/// The last schema revision that called a stored credential a grant.
const REVISION_BEFORE_CREDENTIAL_NAMES: i64 = 11;

async fn exercise_credential_names(pool: &sqlx::PgPool) -> Result<(), String> {
    use bots::BotTriggerStore as _;
    use credentials::{
        CredentialExposure, CredentialId, CredentialProviderConfig, CredentialProviderId,
        CredentialProviderStore as _, CredentialStore as _, RequestHeaderValue,
    };
    use environments::{EnvironmentVariableSource, EnvironmentVariableStore};
    use mcp::{McpRegistryStore as _, McpServerId};
    // A database at the last revision before the rename, as the migrator
    // left it.
    migrate_through(pool, REVISION_BEFORE_CREDENTIAL_NAMES).await?;

    // A credential, and every kind of record that names one, written with
    // the names of that revision.
    let universe_id = Uuid::new_v4();
    let created_by = serde_json::to_value(api::Attribution::Local).expect("attribution");
    pool.execute(sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        r#"INSERT INTO universes (universe_id, handle, created_at_ms) VALUES ('{universe_id}', 'renamed', 1);
         INSERT INTO credentials_vaults (vault_id, universe_id, created_at_ms, updated_at_ms)
         VALUES ('{universe_id}', '{universe_id}', 1, 1);
         INSERT INTO credentials_universe_vaults (universe_id, vault_id, position)
         VALUES ('{universe_id}', '{universe_id}', 0);
         INSERT INTO credentials_grants (vault_id, grant_id, provider_id, provider_kind, created_by, audience, exposure, created_at_ms, updated_at_ms)
         VALUES ('{universe_id}', 'authgrant_token', 'static', 'static_token', '{created_by}', 'https://tracker.example.com', 'retrievable', 1, 1),
                ('{universe_id}', 'authgrant_oauth', 'model:example', 'model_oauth', '{created_by}', NULL, 'brokered', 1, 1);
         INSERT INTO credentials_flows (vault_id, flow_id, client_id, provider_id, provider_kind, created_by, state_hash, pkce_verifier_secret_id, redirect_uri, grant_exposure, grant_id, expires_at_ms, completed_at_ms, created_at_ms, updated_at_ms)
         VALUES ('{universe_id}', 'authflow_done', 'client', 'tracker', 'mcp_oauth', '{created_by}', 'state', 'authsec_verifier', 'https://app.example.com/callback', 'retrievable', 'authgrant_token', 9, 2, 1, 2);
         INSERT INTO credentials_providers (vault_id, provider_id, provider_kind, config_json, created_at_ms, updated_at_ms)
         VALUES ('{universe_id}', 'model:openai', 'model_api_key', '{{"type":"model_api_key"}}', 1, 1),
                ('{universe_id}', 'model:example', 'model_oauth', '{{"type":"model_oauth","grant_id":"authgrant_oauth","audience":"https://api.example.com"}}', 1, 1);
         INSERT INTO mcp_servers (universe_id, server_id, server_url, default_server_label, auth_policy, auth_grant_id, auth_grant_vault_id, revision, created_at_ms, updated_at_ms)
         VALUES ('{universe_id}', 'tracker', 'https://tracker.example.com/mcp', 'tracker', 'required_bearer', 'authgrant_token', '{universe_id}', 1, 1, 1);
         INSERT INTO mcp_server_headers (universe_id, server_id, name, grant_id, grant_vault_id)
         VALUES ('{universe_id}', 'tracker', 'x-api-key', 'authgrant_token', '{universe_id}');
         INSERT INTO mcp_server_headers (universe_id, server_id, name, literal_value)
         VALUES ('{universe_id}', 'tracker', 'x-title', 'Lightspeed');
         INSERT INTO environments (universe_id, environment_id, source_kind, state, state_changed_at_ms, request_id, daemon_endpoint, created_at_ms, updated_at_ms)
         VALUES ('{universe_id}', 'e1', 'external', 'open', 1, 'request-1', 'ws://127.0.0.1:1', 1, 1);
         INSERT INTO environment_credentials (universe_id, environment_id, env_name, source_kind, grant_id, source_vault_id, created_at_ms, updated_at_ms)
         VALUES ('{universe_id}', 'e1', 'TOKEN', 'auth_grant', 'authgrant_token', '{universe_id}', 1, 1);
         INSERT INTO environment_credentials (universe_id, environment_id, env_name, source_kind, auth_provider_id, source_vault_id, created_at_ms, updated_at_ms)
         VALUES ('{universe_id}', 'e1', 'OPENAI_API_KEY', 'auth_provider_credential', 'model:openai', '{universe_id}', 1, 1);
         INSERT INTO bots (universe_id, bot_id, revision, document_json, created_at_ms, updated_at_ms)
         VALUES ('{universe_id}', 'triage', 1, '{{"profileId":"triage"}}', 1, 1);
         INSERT INTO bot_triggers (universe_id, bot_id, trigger_id, kind, revision, document_json, created_at_ms, updated_at_ms)
         VALUES ('{universe_id}', 'triage', 'hook', 'webhook', 1, '{{"kind":"webhook","enabled":true,"verification":{{"scheme":"hmac-sha256","header":"x-signature","prefix":"sha256=","grantId":"authgrant_token"}}}}', 1, 1),
                ('{universe_id}', 'triage', 'feed', 'poll', 1, '{{"kind":"poll","enabled":true,"intervalMs":60000,"cursor":{{"kind":"idSet","id":"id"}},"source":{{"kind":"http","url":"https://feed.example.com/items","headers":{{"grantId":"a plain header"}},"auth":{{"grantId":"authgrant_token","header":"x-token"}}}}}}', 1, 1);"#
    ))))
    .await
    .map_err(|error| format!("seed credential references: {error}"))?;

    PgStore::migrate(pool)
        .await
        .map_err(|error| format!("migrate to the credential names: {error}"))?;
    let status = store_pg::verify_schema(pool)
        .await
        .map_err(|error| error.to_string())?;
    if status.current_revision != REQUIRED_SCHEMA_REVISION {
        return Err(format!("unexpected migrated status: {status:?}"));
    }

    // No relation, column, constraint or index is named after a grant.
    let leftovers: Vec<String> = sqlx::query_scalar(
        "SELECT relname::text FROM pg_class
         WHERE relnamespace = current_schema()::regnamespace AND relname LIKE '%grant%'
         UNION ALL
         SELECT table_name || '.' || column_name FROM information_schema.columns
         WHERE table_schema = current_schema() AND column_name LIKE '%grant%'
         UNION ALL
         SELECT conname::text FROM pg_constraint
         WHERE connamespace = current_schema()::regnamespace AND conname LIKE '%grant%'",
    )
    .fetch_all(pool)
    .await
    .map_err(|error| error.to_string())?;
    if !leftovers.is_empty() {
        return Err(format!("names still mention a grant: {leftovers:?}"));
    }

    // The values moved with their columns.
    let bindings: Vec<(String, String, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT name, source_kind, credential_id, provider_id
         FROM environment_variables ORDER BY name",
    )
    .fetch_all(pool)
    .await
    .map_err(|error| error.to_string())?;
    let expected_bindings = vec![
        (
            "OPENAI_API_KEY".to_owned(),
            "provider_key".to_owned(),
            None,
            Some("model:openai".to_owned()),
        ),
        (
            "TOKEN".to_owned(),
            "credential".to_owned(),
            Some("authgrant_token".to_owned()),
            None,
        ),
    ];
    if bindings != expected_bindings {
        return Err(format!("unexpected binding rows: {bindings:?}"));
    }
    let config: serde_json::Value = sqlx::query_scalar(
        "SELECT config_json FROM credentials_providers WHERE provider_id = 'model:example'",
    )
    .fetch_one(pool)
    .await
    .map_err(|error| error.to_string())?;
    if config
        != serde_json::json!({
            "type": "model_oauth",
            "credential_id": "authgrant_oauth",
            "audience": "https://api.example.com",
        })
    {
        return Err(format!("unexpected model OAuth configuration: {config}"));
    }
    let triggers: Vec<serde_json::Value> =
        sqlx::query_scalar("SELECT document_json FROM bot_triggers ORDER BY trigger_id")
            .fetch_all(pool)
            .await
            .map_err(|error| error.to_string())?;
    let (feed, hook) = (&triggers[0], &triggers[1]);
    if feed["source"]["auth"]
        != serde_json::json!({ "credentialId": "authgrant_token", "header": "x-token" })
        || hook["verification"]
            != serde_json::json!({
                "scheme": "hmac-sha256",
                "header": "x-signature",
                "prefix": "sha256=",
                "credentialId": "authgrant_token",
            })
    {
        return Err(format!("unexpected trigger documents: {triggers:?}"));
    }
    // Only the credential reference is renamed: a header the operator named
    // that way is configuration and stays.
    if feed["source"]["headers"] != serde_json::json!({ "grantId": "a plain header" }) {
        return Err(format!("a plain header changed: {feed}"));
    }

    // The old source kinds no longer pass the check.
    let refused = pool
        .execute(sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "INSERT INTO environment_variables (universe_id, environment_id, name, source_kind, credential_id, vault_id, delivery, created_at_ms, updated_at_ms)
             VALUES ('{universe_id}', 'e1', 'OLD', 'auth_grant', 'authgrant_token', '{universe_id}', 'value', 1, 1)"
        ))))
        .await
        .expect_err("the old source kind must be refused");
    if !matches!(
        refused
            .as_database_error()
            .and_then(|error| error.constraint()),
        Some(
            "environment_variables_source_kind_known" | "environment_variables_source_exactly_one"
        )
    ) {
        return Err(format!("unexpected refusal of the old kind: {refused}"));
    }

    // The stores read every reference under its new name.
    let store = PgStore::new(pool.clone(), store_pg::PgStoreConfig::new(universe_id));
    let credential = store
        .read_credential(&CredentialId::new("authgrant_token"))
        .await
        .map_err(|error| format!("read the credential: {error}"))?;
    if credential.exposure != CredentialExposure::Retrievable
        || credential.audience.as_deref() != Some("https://tracker.example.com")
    {
        return Err(format!("unexpected credential: {credential:?}"));
    }
    let provider = store
        .read_credential_provider(&CredentialProviderId::new("model:example"))
        .await
        .map_err(|error| format!("read the model OAuth provider: {error}"))?;
    if !matches!(
        &provider.config,
        CredentialProviderConfig::ModelOAuth(config)
            if config.credential_id.as_str() == "authgrant_oauth"
    ) {
        return Err(format!("unexpected provider: {provider:?}"));
    }
    let server = store
        .read_server(&McpServerId::new("tracker"))
        .await
        .map_err(|error| format!("read the MCP server: {error}"))?;
    if server.credential_id.as_ref().map(CredentialId::as_str) != Some("authgrant_token")
        || server.credential_vault_id != Some(universe_id)
        || !matches!(
            &server.headers["x-api-key"],
            RequestHeaderValue::Credential { credential_id, vault_id: Some(vault) }
                if credential_id.as_str() == "authgrant_token" && *vault == universe_id
        )
    {
        return Err(format!("unexpected MCP server: {server:?}"));
    }
    let sources: Vec<EnvironmentVariableSource> =
        EnvironmentVariableStore::list_variables(&store, &environments::EnvironmentId::new("e1"))
            .await
            .map_err(|error| format!("list the bindings: {error}"))?
            .into_iter()
            .map(|binding| binding.source)
            .collect();
    if sources
        != [
            EnvironmentVariableSource::ProviderKey {
                provider_id: CredentialProviderId::new("model:openai"),
                vault_id: universe_id,
            },
            EnvironmentVariableSource::Credential {
                credential_id: CredentialId::new("authgrant_token"),
                vault_id: universe_id,
            },
        ]
    {
        return Err(format!("unexpected binding sources: {sources:?}"));
    }
    let bot = bots::BotId::new("triage");
    let hook = store
        .read_bot_trigger(&bot, &bots::BotTriggerId::new("hook"))
        .await
        .map_err(|error| format!("read the webhook trigger: {error}"))?;
    if !matches!(
        &hook.document.spec,
        api::BotTriggerSpec::Webhook {
            verification: api::WebhookVerification::HmacSha256 { credential_id, .. },
            ..
        } if credential_id == "authgrant_token"
    ) {
        return Err(format!("unexpected webhook trigger: {hook:?}"));
    }
    let feed = store
        .read_bot_trigger(&bot, &bots::BotTriggerId::new("feed"))
        .await
        .map_err(|error| format!("read the poll trigger: {error}"))?;
    if !matches!(
        &feed.document.spec,
        api::BotTriggerSpec::Poll {
            source: api::PollSource::Http { auth: Some(auth), .. },
            ..
        } if auth.credential_id == "authgrant_token"
    ) {
        return Err(format!("unexpected poll trigger: {feed:?}"));
    }
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Postgres env"]
async fn removing_sign_in_flows_keeps_oauth_credentials_refreshable() {
    let database_url = std::env::var("LIGHTSPEED_TEST_POSTGRES_URL")
        .expect("LIGHTSPEED_TEST_POSTGRES_URL must be set; run ./dev.sh infra and source scripts/dev/env.sh");
    let admin = PgPoolOptions::new()
        .max_connections(1)
        .connect(&database_url)
        .await
        .expect("connect to live Postgres");
    let schema = format!("lightspeed_flow_removal_test_{}", Uuid::new_v4().simple());
    admin
        .execute(sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            r#"CREATE SCHEMA "{schema}""#
        ))))
        .await
        .expect("create isolated migration schema");
    let options = PgConnectOptions::from_str(&database_url)
        .expect("parse Postgres URL")
        .options([("search_path", schema.as_str())]);
    let pool = PgPoolOptions::new()
        .max_connections(2)
        .connect_with(options)
        .await
        .expect("connect to isolated migration schema");

    let result = exercise_flow_removal(&pool).await;
    pool.close().await;
    admin
        .execute(sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            r#"DROP SCHEMA "{schema}" CASCADE"#
        ))))
        .await
        .expect("drop isolated migration schema");
    result.unwrap_or_else(|message| panic!("sign-in flow removal failed: {message}"));
}

/// The last schema revision with runtime-held sign-in flows.
const REVISION_BEFORE_FLOW_REMOVAL: i64 = 12;

async fn exercise_flow_removal(pool: &sqlx::PgPool) -> Result<(), String> {
    use credentials::{
        CredentialId, CredentialProviderKind, CredentialStore as _, OAuthClientId,
        OAuthClientStore as _, SecretId,
    };
    migrate_through(pool, REVISION_BEFORE_FLOW_REMOVAL).await?;

    // An OAuth credential with its renewal settings, and an unfinished
    // sign-in whose verifier only the flow row refers to.
    let universe_id = Uuid::new_v4();
    let created_by = serde_json::to_value(api::Attribution::Local).expect("attribution");
    pool.execute(sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        r#"INSERT INTO universes (universe_id, handle, created_at_ms) VALUES ('{universe_id}', 'flows', 1);
         INSERT INTO credentials_vaults (vault_id, universe_id, created_at_ms, updated_at_ms)
         VALUES ('{universe_id}', '{universe_id}', 1, 1);
         INSERT INTO credentials_universe_vaults (universe_id, vault_id, position)
         VALUES ('{universe_id}', '{universe_id}', 0);
         INSERT INTO credentials_secrets (vault_id, secret_id, secret_kind, key_id, nonce, ciphertext, created_at_ms, updated_at_ms)
         VALUES ('{universe_id}', 'authsec_verifier', 'auth.oauth.pkce_verifier', 'local-v1', '\x000000000000000000000000', '\x01', 1, 1),
                ('{universe_id}', 'authsec_client', 'auth.oauth.client_secret', 'local-v1', '\x000000000000000000000000', '\x01', 1, 1),
                ('{universe_id}', 'authsec_access', 'auth.oauth.access_token', 'local-v1', '\x000000000000000000000000', '\x01', 1, 1),
                ('{universe_id}', 'authsec_refresh', 'auth.oauth.refresh_token', 'local-v1', '\x000000000000000000000000', '\x01', 1, 1);
         INSERT INTO credentials_clients (vault_id, client_id, provider_id, provider_kind, authorization_endpoint, token_endpoint, remote_client_id, client_secret_secret_id, audience, created_at_ms, updated_at_ms)
         VALUES ('{universe_id}', 'mcp:tracker', 'mcp:tracker', 'mcp_oauth', 'https://login.example.com/authorize', 'https://login.example.com/token', 'registered-client', 'authsec_client', 'https://tracker.example.com/mcp', 1, 1);
         INSERT INTO credentials (vault_id, credential_id, provider_id, provider_kind, created_by, audience, access_token_secret_id, refresh_token_secret_id, oauth_client_id, expires_at_ms, exposure, created_at_ms, updated_at_ms)
         VALUES ('{universe_id}', 'cred_tracker', 'mcp:tracker', 'mcp_oauth', '{created_by}', 'https://tracker.example.com/mcp', 'authsec_access', 'authsec_refresh', 'mcp:tracker', 100, 'brokered', 1, 1);
         INSERT INTO credentials_flows (vault_id, flow_id, client_id, provider_id, provider_kind, created_by, state_hash, pkce_verifier_secret_id, redirect_uri, expires_at_ms, created_at_ms, updated_at_ms)
         VALUES ('{universe_id}', 'authflow_pending', 'mcp:tracker', 'mcp:tracker', 'mcp_oauth', '{created_by}', 'state', 'authsec_verifier', 'https://app.example.com/callback', 9, 1, 1);"#
    ))))
    .await
    .map_err(|error| format!("seed the sign-in state: {error}"))?;

    PgStore::migrate(pool)
        .await
        .map_err(|error| format!("migrate past the flow table: {error}"))?;
    let status = store_pg::verify_schema(pool)
        .await
        .map_err(|error| error.to_string())?;
    if status.current_revision != REQUIRED_SCHEMA_REVISION {
        return Err(format!("unexpected migrated status: {status:?}"));
    }

    let flows: Option<String> = sqlx::query_scalar("SELECT to_regclass('credentials_flows')::text")
        .fetch_one(pool)
        .await
        .map_err(|error| error.to_string())?;
    if flows.is_some() {
        return Err("the flow table must be gone".to_owned());
    }
    let secrets: Vec<String> =
        sqlx::query_scalar("SELECT secret_id FROM credentials_secrets ORDER BY secret_id")
            .fetch_all(pool)
            .await
            .map_err(|error| error.to_string())?;
    if secrets != ["authsec_access", "authsec_client", "authsec_refresh"] {
        return Err(format!(
            "only the verifier may leave with the flows: {secrets:?}"
        ));
    }

    // The credential still reaches its renewal settings.
    let store = PgStore::new(pool.clone(), store_pg::PgStoreConfig::new(universe_id));
    let credential = store
        .read_credential(&CredentialId::new("cred_tracker"))
        .await
        .map_err(|error| format!("read the credential: {error}"))?;
    if credential.provider_kind != CredentialProviderKind::McpOAuth
        || credential.oauth_client != Some(OAuthClientId::new("mcp:tracker"))
        || credential.refresh_token_secret != Some(SecretId::new("authsec_refresh"))
    {
        return Err(format!("unexpected credential: {credential:?}"));
    }
    let client = store
        .read_oauth_client(&OAuthClientId::new("mcp:tracker"))
        .await
        .map_err(|error| format!("read the renewal settings: {error}"))?;
    if client.token_endpoint != "https://login.example.com/token"
        || client.client_secret != Some(SecretId::new("authsec_client"))
    {
        return Err(format!("unexpected renewal settings: {client:?}"));
    }
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Postgres env"]
async fn what_named_jobs_is_changed_or_removed() {
    let database_url = std::env::var("LIGHTSPEED_TEST_POSTGRES_URL")
        .expect("LIGHTSPEED_TEST_POSTGRES_URL must be set; run ./dev.sh infra and source scripts/dev/env.sh");
    let admin = PgPoolOptions::new()
        .max_connections(1)
        .connect(&database_url)
        .await
        .expect("connect to live Postgres");
    let schema = format!("lightspeed_jobs_access_test_{}", Uuid::new_v4().simple());
    admin
        .execute(sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            r#"CREATE SCHEMA "{schema}""#
        ))))
        .await
        .expect("create isolated migration schema");
    let options = PgConnectOptions::from_str(&database_url)
        .expect("parse Postgres URL")
        .options([("search_path", schema.as_str())]);
    let pool = PgPoolOptions::new()
        .max_connections(2)
        .connect_with(options)
        .await
        .expect("connect to isolated migration schema");

    let result = exercise_jobs_access(&pool).await;
    pool.close().await;
    admin
        .execute(sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            r#"DROP SCHEMA "{schema}" CASCADE"#
        ))))
        .await
        .expect("drop isolated migration schema");
    result.unwrap_or_else(|message| panic!("removing jobs failed: {message}"));
}

/// The last schema revision with an access level above `exec`.
const REVISION_WITH_JOBS_ACCESS: i64 = 19;

async fn exercise_jobs_access(pool: &sqlx::PgPool) -> Result<(), String> {
    use profiles::ProfileStore as _;

    migrate_through(pool, REVISION_WITH_JOBS_ACCESS).await?;
    let universe_id = Uuid::new_v4();
    let document = |accesses: [&str; 3]| {
        json!({
            "config": {
                "features": {
                    "environments": {
                        "selection": true,
                        "environments": [
                            {"environmentId": "first", "access": accesses[0], "default": true},
                            {"environmentId": "second", "access": accesses[1], "workingDirectory": "/srv"},
                            {"environmentId": "third", "access": accesses[2]},
                        ],
                    },
                    "timers": {},
                },
            },
            "instructions": {"type": "text", "text": "Never mention jobs."},
        })
    };
    let profiles = [
        ("mixed", document(["read", "jobs", "jobs"])),
        ("untouched", document(["read", "edit", "exec"])),
        ("empty", json!({})),
    ];
    sqlx::query(
        "INSERT INTO universes (universe_id, handle, created_at_ms) VALUES ($1, 'jobs', 1)",
    )
    .bind(universe_id)
    .execute(pool)
    .await
    .map_err(|error| format!("insert the universe: {error}"))?;
    for (profile_id, document) in &profiles {
        sqlx::query(
            "INSERT INTO agent_profiles (universe_id, profile_id, revision, document_json, created_at_ms, updated_at_ms)
             VALUES ($1, $2, 4, $3, 1, 1)",
        )
        .bind(universe_id)
        .bind(profile_id)
        .bind(document)
        .execute(pool)
        .await
        .map_err(|error| format!("insert profile {profile_id}: {error}"))?;
    }
    sqlx::query(
        "INSERT INTO bots (universe_id, bot_id, revision, document_json, created_at_ms, updated_at_ms)
         VALUES ($1, 'bot', 1, '{}', 1, 1)",
    )
    .bind(universe_id)
    .execute(pool)
    .await
    .map_err(|error| format!("insert the bot: {error}"))?;
    for (trigger_id, source) in [
        ("command", json!({"kind": "exec", "argv": ["./check.sh"]})),
        ("url", json!({"kind": "http", "url": "https://example.com"})),
    ] {
        sqlx::query(
            "INSERT INTO bot_triggers (universe_id, bot_id, trigger_id, kind, revision, document_json, created_at_ms, updated_at_ms)
             VALUES ($1, 'bot', $2, 'poll', 1, $3, 1, 1)",
        )
        .bind(universe_id)
        .bind(trigger_id)
        .bind(json!({"kind": "poll", "source": source}))
        .execute(pool)
        .await
        .map_err(|error| format!("insert trigger {trigger_id}: {error}"))?;
    }

    PgStore::migrate(pool)
        .await
        .map_err(|error| format!("migrate past the jobs access: {error}"))?;

    let triggers: Vec<String> = sqlx::query_scalar("SELECT trigger_id FROM bot_triggers")
        .fetch_all(pool)
        .await
        .map_err(|error| error.to_string())?;
    if triggers != ["url"] {
        return Err(format!("unexpected triggers: {triggers:?}"));
    }

    for (profile_id, expected, revision) in [
        ("mixed", document(["read", "exec", "exec"]), 5),
        ("untouched", document(["read", "edit", "exec"]), 4),
        ("empty", json!({}), 4),
    ] {
        let (stored, stored_revision): (serde_json::Value, i64) = sqlx::query_as(
            "SELECT document_json, revision FROM agent_profile_revisions WHERE universe_id = $1 AND profile_id = $2",
        )
        .bind(universe_id)
        .bind(profile_id)
        .fetch_one(pool)
        .await
        .map_err(|error| error.to_string())?;
        if stored != expected || stored_revision != revision {
            return Err(format!(
                "unexpected {profile_id} at revision {stored_revision}: {stored}"
            ));
        }
    }

    // The history of a profile starts with the state that it had.
    let store = PgStore::new(pool.clone(), store_pg::PgStoreConfig::new(universe_id));
    let id = api::ProfileId::new("untouched");
    let revisions = store
        .list_agent_profile_revisions(&id, None, 10)
        .await
        .map_err(|error| format!("list the revisions: {error}"))?;
    if revisions.iter().map(|r| r.revision).ne([4]) {
        return Err(format!("unexpected revisions: {revisions:?}"));
    }
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Postgres env"]
async fn existing_workspaces_get_a_revision_for_their_head() {
    let database_url = std::env::var("LIGHTSPEED_TEST_POSTGRES_URL")
        .expect("LIGHTSPEED_TEST_POSTGRES_URL must be set; run ./dev.sh infra and source scripts/dev/env.sh");
    let admin = PgPoolOptions::new()
        .max_connections(1)
        .connect(&database_url)
        .await
        .expect("connect to live Postgres");
    let schema = format!(
        "lightspeed_workspace_revisions_test_{}",
        Uuid::new_v4().simple()
    );
    admin
        .execute(sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            r#"CREATE SCHEMA "{schema}""#
        ))))
        .await
        .expect("create isolated migration schema");
    let options = PgConnectOptions::from_str(&database_url)
        .expect("parse Postgres URL")
        .options([("search_path", schema.as_str())]);
    let pool = PgPoolOptions::new()
        .max_connections(2)
        .connect_with(options)
        .await
        .expect("connect to isolated migration schema");

    let result = exercise_workspace_revisions(&pool).await;
    pool.close().await;
    admin
        .execute(sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            r#"DROP SCHEMA "{schema}" CASCADE"#
        ))))
        .await
        .expect("drop isolated migration schema");
    result.unwrap_or_else(|message| panic!("adding workspace revisions failed: {message}"));
}

/// The last schema revision that remembers only the head of a workspace.
const REVISION_BEFORE_WORKSPACE_REVISIONS: i64 = 20;

async fn exercise_workspace_revisions(pool: &sqlx::PgPool) -> Result<(), String> {
    use vfs::{RevisionAuthor, RevisionKind, VfsWorkspaceStore as _};

    migrate_through(pool, REVISION_BEFORE_WORKSPACE_REVISIONS).await?;
    let universe_id = Uuid::new_v4();
    pool.execute(sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO universes (universe_id, handle, created_at_ms)
         VALUES ('{universe_id}', 'revisions', 1);
         INSERT INTO cas_blobs (universe_id, digest, byte_len, storage_kind, inline_bytes, created_at_ms, touched_at_ms)
         VALUES ('{universe_id}', repeat('a', 64), 0, 'inline', '', 1, 1);
         INSERT INTO vfs_workspaces (universe_id, workspace_id, head_snapshot_digest, head_files, head_bytes, revision, created_at_ms, updated_at_ms)
         VALUES ('{universe_id}', 'library', repeat('a', 64), 3, 42, 7, 10, 20);"
    ))))
    .await
    .map_err(|error| format!("seed a workspace: {error}"))?;

    PgStore::migrate(pool)
        .await
        .map_err(|error| format!("migrate to workspace revisions: {error}"))?;

    let store = PgStore::new(pool.clone(), store_pg::PgStoreConfig::new(universe_id));
    let id = vfs::VfsWorkspaceId::new("library");
    let revisions = store
        .list_revisions(&id, None, 10)
        .await
        .map_err(|error| format!("list the revisions: {error}"))?;
    let expected = vfs::VfsWorkspaceRevision {
        revision: 7,
        snapshot_ref: harness::BlobRef::parse(format!("sha256:{}", "a".repeat(64)))
            .map_err(|error| error.to_string())?,
        totals: vfs::VfsTotals {
            files: 3,
            bytes: 42,
        },
        created_at_ms: 20,
        kind: RevisionKind::Change,
        author: RevisionAuthor::System,
        source_revision: None,
    };
    if revisions != [expected] {
        return Err(format!("unexpected revisions: {revisions:?}"));
    }
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Postgres env"]
async fn existing_delegations_become_released_assignments_of_their_tree() {
    let database_url = std::env::var("LIGHTSPEED_TEST_POSTGRES_URL")
        .expect("LIGHTSPEED_TEST_POSTGRES_URL must be set; run ./dev.sh infra and source scripts/dev/env.sh");
    let admin = PgPoolOptions::new()
        .max_connections(1)
        .connect(&database_url)
        .await
        .expect("connect to live Postgres");
    let schema = format!("lightspeed_assignments_test_{}", Uuid::new_v4().simple());
    admin
        .execute(sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            r#"CREATE SCHEMA "{schema}""#
        ))))
        .await
        .expect("create isolated migration schema");
    let options = PgConnectOptions::from_str(&database_url)
        .expect("parse Postgres URL")
        .options([("search_path", schema.as_str())]);
    let pool = PgPoolOptions::new()
        .max_connections(2)
        .connect_with(options)
        .await
        .expect("connect to isolated migration schema");

    let result = exercise_assignments(&pool).await;
    pool.close().await;
    admin
        .execute(sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            r#"DROP SCHEMA "{schema}" CASCADE"#
        ))))
        .await
        .expect("drop isolated migration schema");
    result.unwrap_or_else(|message| panic!("moving delegations failed: {message}"));
}

/// The last schema revision with a table for the delegations of sub-agents.
const REVISION_BEFORE_ASSIGNMENTS: i64 = 27;

async fn exercise_assignments(pool: &sqlx::PgPool) -> Result<(), String> {
    migrate_through(pool, REVISION_BEFORE_ASSIGNMENTS).await?;
    let universe_id = Uuid::new_v4();
    // A tree of three, and a fork of the child, which is a root but is deleted with the tree.
    pool.execute(sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        r#"INSERT INTO universes (universe_id, handle, created_at_ms) VALUES ('{universe_id}', 'tree', 1);
         INSERT INTO sessions (universe_id, session_id, retention_root_session_id, head_seq, source_session_id, source_seq,
                               origin_json, origin_root_session_id, origin_parent_session_id, created_at_ms, updated_at_ms)
         VALUES ('{universe_id}', 'root', 'root', NULL, NULL, NULL, NULL, NULL, NULL, 1, 1),
                ('{universe_id}', 'child', 'root', NULL, NULL, NULL, '{{}}', 'root', 'root', 1, 1),
                ('{universe_id}', 'grandchild', 'root', NULL, NULL, NULL, '{{}}', 'root', 'child', 1, 1),
                ('{universe_id}', 'fork', 'root', 1, 'child', 1, NULL, NULL, NULL, 1, 1);
         INSERT INTO session_subagent_delegations (universe_id, execution_id, parent_session_id, child_session_id, submission_id, released)
         VALUES ('{universe_id}', 'running', 'child', 'grandchild', 'subagent_run_1', false),
                ('{universe_id}', 'ended', 'root', 'child', 'subagent_run_2', true),
                ('{universe_id}', 'cancelled', 'root', NULL, NULL, true);"#
    ))))
    .await
    .map_err(|error| format!("seed the tree: {error}"))?;

    PgStore::migrate(pool)
        .await
        .map_err(|error| format!("migrate to the assignments: {error}"))?;

    let roots: Vec<(String, String)> =
        sqlx::query_as("SELECT session_id, root_session_id FROM sessions ORDER BY session_id")
            .fetch_all(pool)
            .await
            .map_err(|error| error.to_string())?;
    let expected = [
        ("child", "root"),
        ("fork", "fork"),
        ("grandchild", "root"),
        ("root", "root"),
    ]
    .map(|(session, root)| (session.to_owned(), root.to_owned()));
    if roots != expected {
        return Err(format!("unexpected roots: {roots:?}"));
    }
    let assignments: Vec<(String, String, String, Option<String>, bool)> = sqlx::query_as(
        "SELECT execution_id, caller_session_id, caller_root_session_id, target_session_id, released
         FROM session_assignments ORDER BY execution_id",
    )
    .fetch_all(pool)
    .await
    .map_err(|error| error.to_string())?;
    let expected = [
        ("cancelled", "root", None),
        ("ended", "root", Some("child")),
        ("running", "child", Some("grandchild")),
    ]
    .map(|(execution, caller, target)| {
        (
            execution.to_owned(),
            caller.to_owned(),
            "root".to_owned(),
            target.map(str::to_owned),
            true,
        )
    });
    if assignments != expected {
        return Err(format!("unexpected assignments: {assignments:?}"));
    }
    // The shape of an origin stays protected without the column that was dropped.
    if pool
        .execute("UPDATE sessions SET origin_json = NULL WHERE session_id = 'child'")
        .await
        .is_ok()
    {
        return Err("a child must keep its origin".to_owned());
    }
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Postgres env"]
async fn stored_configurations_get_one_section_for_other_agents() {
    let database_url = std::env::var("LIGHTSPEED_TEST_POSTGRES_URL")
        .expect("LIGHTSPEED_TEST_POSTGRES_URL must be set; run ./dev.sh infra and source scripts/dev/env.sh");
    let admin = PgPoolOptions::new()
        .max_connections(1)
        .connect(&database_url)
        .await
        .expect("connect to live Postgres");
    let schema = format!("lightspeed_agents_test_{}", Uuid::new_v4().simple());
    admin
        .execute(sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            r#"CREATE SCHEMA "{schema}""#
        ))))
        .await
        .expect("create isolated migration schema");
    let options = PgConnectOptions::from_str(&database_url)
        .expect("parse Postgres URL")
        .options([("search_path", schema.as_str())]);
    let pool = PgPoolOptions::new()
        .max_connections(2)
        .connect_with(options)
        .await
        .expect("connect to isolated migration schema");

    let result = exercise_agent_settings(&pool).await;
    pool.close().await;
    admin
        .execute(sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            r#"DROP SCHEMA "{schema}" CASCADE"#
        ))))
        .await
        .expect("drop isolated migration schema");
    result.unwrap_or_else(|message| panic!("moving the settings failed: {message}"));
}

/// The last schema revision with `subagents` in configurations.
const REVISION_BEFORE_AGENT_SETTINGS: i64 = 28;

async fn exercise_agent_settings(pool: &sqlx::PgPool) -> Result<(), String> {
    migrate_through(pool, REVISION_BEFORE_AGENT_SETTINGS).await?;
    let universe_id = Uuid::new_v4();
    let cases = [
        (
            r#"{"instructions": "Lead", "subagents": {"agents": ["tester"], "maxDepth": 3}, "environmentUse": {"access": "exec", "skills": true, "agents": true}}"#,
            r#"{"instructions": "Lead", "agents": {"profiles": ["tester"], "installed": "all", "maxDepth": 3}, "environmentUse": {"access": "exec", "skills": true}}"#,
        ),
        (
            r#"{"environmentUse": {"access": "exec", "agents": true}}"#,
            r#"{"environmentUse": {"access": "exec"}, "agents": {"installed": "all"}}"#,
        ),
        (
            r#"{"environmentUse": {"access": "exec", "agents": false}, "subagents": {}}"#,
            r#"{"environmentUse": {"access": "exec"}, "agents": {}}"#,
        ),
        (
            r#"{"environmentUse": {"access": "read"}}"#,
            r#"{"environmentUse": {"access": "read"}}"#,
        ),
    ];
    sqlx::query(
        "INSERT INTO universes (universe_id, handle, created_at_ms) VALUES ($1, 'agents', 1)",
    )
    .bind(universe_id)
    .execute(pool)
    .await
    .map_err(|error| error.to_string())?;
    for (index, (old, _)) in cases.iter().enumerate() {
        let id = format!("case-{index}");
        for statement in [
            "INSERT INTO agent_profiles (universe_id, profile_id, current_revision, created_at_ms, updated_at_ms) VALUES ($1, $2, 1, 1, 1) RETURNING $3::jsonb",
            "INSERT INTO agent_profile_revisions (universe_id, profile_id, revision, document_json, saved_at_ms) VALUES ($1, $2, 1, $3::jsonb, 1)",
            "INSERT INTO sessions (universe_id, session_id, root_session_id, retention_root_session_id, created_at_ms, updated_at_ms) VALUES ($1, $2, $2, $2, 1, 1) RETURNING $3::jsonb",
            "INSERT INTO session_configs (universe_id, session_id, config_json, model_provider_id, model_api_kind, model, revision, updated_at_ms) VALUES ($1, $2, $3::jsonb, 'openai', 'openai:responses', 'test', 1, 1)",
        ] {
            sqlx::query(statement)
                .bind(universe_id)
                .bind(&id)
                .bind(old)
                .execute(pool)
                .await
                .map_err(|error| format!("{statement}: {error}"))?;
        }
    }

    PgStore::migrate(pool)
        .await
        .map_err(|error| format!("migrate the settings: {error}"))?;

    for (index, (old, new)) in cases.iter().enumerate() {
        let expected: serde_json::Value = serde_json::from_str(new).unwrap();
        for query in [
            "SELECT document_json FROM agent_profile_revisions WHERE profile_id = $1",
            "SELECT config_json FROM session_configs WHERE session_id = $1",
        ] {
            let stored: serde_json::Value = sqlx::query_scalar(query)
                .bind(format!("case-{index}"))
                .fetch_one(pool)
                .await
                .map_err(|error| error.to_string())?;
            if stored != expected {
                return Err(format!("{old} became {stored}, not {expected}"));
            }
        }
    }
    Ok(())
}
