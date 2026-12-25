//! Credential vaults and each universe's vault list.
//!
//! A vault holds credentials and model providers. Every universe has its own
//! vault, with the universe's id, created and removed with it. A shared vault
//! stands alone, has a handle, and reaches universes only through their vault
//! lists: the own vault first, then up to seven shared vaults in the order
//! the deployment attached them.
//!
//! Everything here runs against the shared pool, above the vault-bound
//! [`PgStore`](crate::PgStore): attaching a vault is a deployment act, and
//! the lookups through a list span several vaults. The credential traits of
//! a store bound to one vault ([`PgStore::for_vault`](crate::PgStore::for_vault))
//! serve its contents.

// Formatted SQL uses internal schema fragments; request values use bind parameters.
use std::collections::{BTreeMap, BTreeSet};

use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::PgStoreError;
use crate::deployment::{is_valid_universe_handle, validate_metadata};

/// Most vaults in one universe's list, its own included.
pub const UNIVERSE_VAULTS_MAX: usize = 8;

/// Longest display name of a shared vault, as of a universe.
pub const VAULT_DISPLAY_NAME_MAX_CHARS: usize = 120;

/// Whether a vault is a universe's own or a shared one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VaultKind {
    /// A universe's own vault, with the universe's id.
    Own,
    /// A standalone vault attached to universes through their lists.
    Shared,
}

impl VaultKind {
    /// Whether a provider created without a `bindable` setting may have its
    /// key bound into environments: in a universe's own vault, as before
    /// vaults existed; in a shared vault only when its owner says so.
    pub fn provider_bindable_default(self) -> bool {
        match self {
            Self::Own => credentials::OWN_VAULT_PROVIDER_BINDABLE_DEFAULT,
            Self::Shared => false,
        }
    }
}

/// A shared vault.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VaultRecord {
    pub vault_id: Uuid,
    pub handle: String,
    pub display_name: Option<String>,
    pub metadata: BTreeMap<String, String>,
    /// How many universes have the vault in their list.
    pub universes: u64,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

/// One entry of a universe's vault list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UniverseVaultEntry {
    pub vault_id: Uuid,
    /// 0 for the universe's own vault, then 1 to 7 in lookup order.
    pub position: u32,
    /// Whether this is the universe's own vault.
    pub own: bool,
    /// A shared vault's handle; `None` for the own vault.
    pub handle: Option<String>,
    pub display_name: Option<String>,
}

const VAULT_SELECT: &str = r#"
    SELECT
        v.vault_id,
        v.handle,
        v.display_name,
        v.metadata_json,
        v.created_at_ms,
        v.updated_at_ms,
        (SELECT count(*) FROM credentials_universe_vaults l
            WHERE l.vault_id = v.vault_id) AS universes
    FROM credentials_vaults v
"#;

const VAULT_HANDLE_KEY: &str = "credentials_vaults_handle_key";

/// The foreign keys from a universe's records to its vault list.
const REFERENCE_VAULT_FKS: [&str; 3] = [
    "mcp_servers_credential_vault_fk",
    "mcp_server_headers_credential_vault_fk",
    "environment_credentials_vault_fk",
];

/// Create a shared vault. Idempotent by handle: when a vault with `handle`
/// exists it is returned with `false`, unless `vault_id` names another
/// vault. The id is generated when not given; it may not be the id of a
/// universe, existing or deleted, or of another vault.
pub async fn create_vault(
    pool: &PgPool,
    vault_id: Option<Uuid>,
    handle: &str,
    display_name: Option<&str>,
    metadata: &BTreeMap<String, String>,
) -> Result<(VaultRecord, bool), PgStoreError> {
    validate_vault_handle(handle)?;
    validate_vault_display_name(display_name)?;
    validate_vault_metadata(metadata)?;
    let requested = vault_id;
    let vault_id = requested.unwrap_or_else(Uuid::new_v4);
    // An existing vault with the handle is the one asked for, unless the
    // caller asked for another id.
    let same_vault =
        |existing: &VaultRecord| requested.is_none_or(|requested| requested == existing.vault_id);
    let mut tx = pool.begin().await?;
    // The lock universe creation takes, so a universe and a shared vault
    // never claim one id at once.
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(vault_id.to_string())
        .execute(&mut *tx)
        .await?;
    if let Some(existing) = read_vault_by_handle(&mut *tx, handle).await? {
        return if same_vault(&existing) {
            Ok((existing, false))
        } else {
            Err(PgStoreError::VaultHandleTaken {
                handle: handle.to_owned(),
            })
        };
    }
    let universe_id_taken: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM universes WHERE universe_id = $1) OR EXISTS(SELECT 1 FROM universes_deleted WHERE universe_id = $1)",
    )
    .bind(vault_id)
    .fetch_one(&mut *tx)
    .await?;
    if universe_id_taken {
        return Err(PgStoreError::VaultIdTaken { vault_id });
    }
    let now = now_ms()?;
    let inserted = sqlx::query(
        r#"
        INSERT INTO credentials_vaults
            (vault_id, universe_id, handle, display_name, metadata_json, created_at_ms, updated_at_ms)
        VALUES ($1, NULL, $2, $3, $4, $5, $5)
        ON CONFLICT DO NOTHING
        "#,
    )
    .bind(vault_id)
    .bind(handle)
    .bind(display_name)
    .bind(serde_json::json!(metadata))
    .bind(now)
    .execute(&mut *tx)
    .await?;
    if inserted.rows_affected() == 0 {
        // Another writer took the handle after the read above, or the id is
        // another vault's.
        drop(tx);
        return match read_vault_by_handle(pool, handle).await? {
            Some(existing) if same_vault(&existing) => Ok((existing, false)),
            Some(_) => Err(PgStoreError::VaultHandleTaken {
                handle: handle.to_owned(),
            }),
            None => Err(PgStoreError::VaultIdTaken { vault_id }),
        };
    }
    let record = read_shared_vault(&mut *tx, vault_id, false)
        .await?
        .ok_or_else(|| PgStoreError::Store {
            message: format!("vault {vault_id} vanished during create"),
        })?;
    tx.commit().await?;
    Ok((record, true))
}

/// Shared vaults whose metadata contains `metadata`, ordered by handle.
pub async fn list_vaults(
    pool: &PgPool,
    metadata: &BTreeMap<String, String>,
) -> Result<Vec<VaultRecord>, PgStoreError> {
    validate_vault_metadata(metadata)?;
    let query = format!(
        "{VAULT_SELECT} WHERE v.universe_id IS NULL AND v.metadata_json @> $1 ORDER BY v.handle"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(query))
        .bind(serde_json::json!(metadata))
        .fetch_all(pool)
        .await?;
    rows.iter().map(vault_from_row).collect()
}

/// A shared vault; `None` when there is none with this id. A universe's own
/// vault is not read here.
pub async fn read_vault(
    pool: &PgPool,
    vault_id: Uuid,
) -> Result<Option<VaultRecord>, PgStoreError> {
    read_shared_vault(pool, vault_id, false).await
}

/// Change a shared vault's handle, display name or metadata; a value left
/// out stays. `None` when there is no shared vault with this id.
pub async fn put_vault(
    pool: &PgPool,
    vault_id: Uuid,
    handle: Option<&str>,
    display_name: Option<&str>,
    metadata: Option<&BTreeMap<String, String>>,
) -> Result<Option<VaultRecord>, PgStoreError> {
    if let Some(handle) = handle {
        validate_vault_handle(handle)?;
    }
    validate_vault_display_name(display_name)?;
    if let Some(metadata) = metadata {
        validate_vault_metadata(metadata)?;
    }
    let mut tx = pool.begin().await?;
    let result = sqlx::query(
        r#"
        UPDATE credentials_vaults
        SET handle = COALESCE($2, handle),
            display_name = COALESCE($3, display_name),
            metadata_json = COALESCE($4, metadata_json),
            updated_at_ms = GREATEST(updated_at_ms, $5)
        WHERE vault_id = $1 AND universe_id IS NULL
        "#,
    )
    .bind(vault_id)
    .bind(handle)
    .bind(display_name)
    .bind(metadata.map(|metadata| serde_json::json!(metadata)))
    .bind(now_ms()?)
    .execute(&mut *tx)
    .await
    .map_err(|error| {
        if unique_constraint(&error) == Some(VAULT_HANDLE_KEY) {
            PgStoreError::VaultHandleTaken {
                handle: handle.unwrap_or_default().to_owned(),
            }
        } else {
            error.into()
        }
    })?;
    if result.rows_affected() == 0 {
        return Ok(None);
    }
    let record = read_shared_vault(&mut *tx, vault_id, false).await?;
    tx.commit().await?;
    Ok(record)
}

/// Delete a shared vault and everything in it; `false` when there is no
/// shared vault with this id. Refused while a universe has the vault.
///
/// The delete cascades from the vault row into several tables in one
/// statement, and their checks run in the order the foreign keys were made:
/// the credentials go before the providers, so a provider header naming a credential
/// of the same vault would still be there when the credential's removal is
/// checked. Constraints are therefore deferred to commit, as a universe
/// delete defers them, and judged once the whole cascade is done.
pub async fn delete_vault(pool: &PgPool, vault_id: Uuid) -> Result<bool, PgStoreError> {
    let mut tx = pool.begin().await?;
    // Every attach locks the vault row for key share before its list row
    // commits, so once this lock is held no further attach can commit
    // before the delete does.
    if read_shared_vault(&mut *tx, vault_id, true).await?.is_none() {
        return Ok(false);
    }
    // Count again in a statement of its own. The locking read counted under
    // the snapshot it started with; an attach that committed while that read
    // waited for the lock shows only in a newer snapshot.
    let universes: i64 =
        sqlx::query_scalar("SELECT count(*) FROM credentials_universe_vaults WHERE vault_id = $1")
            .bind(vault_id)
            .fetch_one(&mut *tx)
            .await?;
    if universes > 0 {
        return Err(PgStoreError::VaultAttached {
            vault_id,
            universes: u64::try_from(universes).unwrap_or_default(),
        });
    }
    // With no universe left holding the vault, deferring loses no check:
    // the list's foreign key is still judged at commit, and the row lock
    // keeps any new list row out until then.
    sqlx::query("SET CONSTRAINTS ALL DEFERRED")
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM credentials_vaults WHERE vault_id = $1 AND universe_id IS NULL")
        .bind(vault_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(true)
}

/// The shared vault a reference names, by its UUID or by its handle. A
/// universe's own vault is not found here.
pub async fn resolve_shared_vault(pool: &PgPool, reference: &str) -> Result<Uuid, PgStoreError> {
    let query = match Uuid::parse_str(reference) {
        Ok(vault_id) => sqlx::query_scalar(
            "SELECT vault_id FROM credentials_vaults WHERE vault_id = $1 AND universe_id IS NULL",
        )
        .bind(vault_id),
        Err(_) if is_valid_universe_handle(reference) => sqlx::query_scalar(
            "SELECT vault_id FROM credentials_vaults WHERE handle = $1 AND universe_id IS NULL",
        )
        .bind(reference),
        Err(_) => {
            return Err(PgStoreError::VaultNotFound {
                vault: reference.to_owned(),
            });
        }
    };
    query
        .fetch_optional(pool)
        .await?
        .ok_or_else(|| PgStoreError::VaultNotFound {
            vault: reference.to_owned(),
        })
}

/// A universe's vaults in lookup order, its own first. Empty when the
/// universe does not exist.
pub async fn read_universe_vaults(
    pool: &PgPool,
    universe_id: Uuid,
) -> Result<Vec<UniverseVaultEntry>, PgStoreError> {
    read_universe_vaults_in(pool, universe_id).await
}

/// Replace the shared vaults of a universe's list with `shared`, in order,
/// after its own vault. Refused when a vault is listed twice, the list grows
/// past [`UNIVERSE_VAULTS_MAX`], a vault is not a shared vault, or a vault
/// left out is still named by one of the universe's MCP servers or
/// environment bindings. Returns the new list.
pub async fn put_universe_vaults(
    pool: &PgPool,
    universe_id: Uuid,
    shared: &[Uuid],
) -> Result<Vec<UniverseVaultEntry>, PgStoreError> {
    validate_shared_list(shared)?;
    let mut tx = pool.begin().await?;
    // Serialize list writes of one universe, and fence them against deletion.
    let active: Option<Uuid> = sqlx::query_scalar(
        "SELECT universe_id FROM universes WHERE universe_id = $1 AND deleting_at_ms IS NULL FOR UPDATE",
    )
    .bind(universe_id)
    .fetch_optional(&mut *tx)
    .await?;
    if active.is_none() {
        return Err(PgStoreError::UniverseNotFound { universe_id });
    }
    require_shared_vaults(&mut tx, shared).await?;
    let current = read_universe_vaults_in(&mut *tx, universe_id).await?;
    let removed: Vec<Uuid> = current
        .iter()
        .filter(|entry| !entry.own && !shared.contains(&entry.vault_id))
        .map(|entry| entry.vault_id)
        .collect();
    for vault_id in &removed {
        let references = vault_references(&mut *tx, universe_id, *vault_id).await?;
        if !references.is_empty() {
            return Err(PgStoreError::VaultStillReferenced {
                vault_id: *vault_id,
                references,
            });
        }
    }
    write_shared_list(&mut tx, universe_id, &removed, shared)
        .await
        .map_err(
            |error| match (foreign_key_constraint(&error), removed.first()) {
                // A reference written after the check above.
                (Some(constraint), Some(vault_id)) if REFERENCE_VAULT_FKS.contains(&constraint) => {
                    PgStoreError::VaultStillReferenced {
                        vault_id: *vault_id,
                        references: Vec::new(),
                    }
                }
                _ => error.into(),
            },
        )?;
    let list = read_universe_vaults_in(&mut *tx, universe_id).await?;
    tx.commit().await?;
    Ok(list)
}

/// The first vault of a universe's list that holds the provider with this
/// row id (`model:openai`), or `None` when none does.
pub async fn find_provider_vault(
    pool: &PgPool,
    universe_id: Uuid,
    provider_id: &str,
) -> Result<Option<Uuid>, PgStoreError> {
    Ok(sqlx::query_scalar(
        r#"
        SELECT l.vault_id
        FROM credentials_universe_vaults l
        JOIN credentials_providers p
          ON p.vault_id = l.vault_id AND p.provider_id = $2
        WHERE l.universe_id = $1
        ORDER BY l.position
        LIMIT 1
        "#,
    )
    .bind(universe_id)
    .bind(provider_id)
    .fetch_optional(pool)
    .await?)
}

/// The first vault of a universe's list that holds the credential
/// with this id, or `None` when none does.
pub async fn find_credential_vault(
    pool: &PgPool,
    universe_id: Uuid,
    credential_id: &str,
) -> Result<Option<Uuid>, PgStoreError> {
    Ok(sqlx::query_scalar(
        r#"
        SELECT l.vault_id
        FROM credentials_universe_vaults l
        JOIN credentials g
          ON g.vault_id = l.vault_id AND g.credential_id = $2
        WHERE l.universe_id = $1
        ORDER BY l.position
        LIMIT 1
        "#,
    )
    .bind(universe_id)
    .bind(credential_id)
    .fetch_optional(pool)
    .await?)
}

/// Whether the vault is in the universe's list, its own vault included.
pub async fn vault_attached(
    pool: &PgPool,
    universe_id: Uuid,
    vault_id: Uuid,
) -> Result<bool, PgStoreError> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM credentials_universe_vaults WHERE universe_id = $1 AND vault_id = $2)",
    )
    .bind(universe_id)
    .bind(vault_id)
    .fetch_one(pool)
    .await?)
}

/// The kind of an existing vault that may take writes. Refused when the
/// vault does not exist, or when it is the own vault of a universe that is
/// being deleted.
pub(crate) async fn active_vault_kind<'e, E>(
    executor: E,
    vault_id: Uuid,
) -> Result<VaultKind, PgStoreError>
where
    E: sqlx::PgExecutor<'e>,
{
    let row: Option<(Option<Uuid>, bool)> = sqlx::query_as(
        r#"
        SELECT v.universe_id, COALESCE(u.deleting_at_ms IS NOT NULL, false)
        FROM credentials_vaults v
        LEFT JOIN universes u ON u.universe_id = v.universe_id
        WHERE v.vault_id = $1
        "#,
    )
    .bind(vault_id)
    .fetch_optional(executor)
    .await?;
    match row {
        None => Err(PgStoreError::VaultNotFound {
            vault: vault_id.to_string(),
        }),
        Some((Some(universe_id), true)) => Err(PgStoreError::UniverseDeleted { universe_id }),
        Some((Some(_), false)) => Ok(VaultKind::Own),
        Some((None, _)) => Ok(VaultKind::Shared),
    }
}

/// Insert a new universe's own vault and the first row of its list, then
/// attach `shared` after it. Runs inside universe creation, which holds the
/// universe's creation lock.
pub(crate) async fn create_own_vault(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    universe_id: Uuid,
    shared: &[Uuid],
) -> Result<(), PgStoreError> {
    sqlx::query(
        r#"
        INSERT INTO credentials_vaults (vault_id, universe_id, created_at_ms, updated_at_ms)
        SELECT universe_id, universe_id, created_at_ms, created_at_ms
        FROM universes WHERE universe_id = $1
        "#,
    )
    .bind(universe_id)
    .execute(&mut **tx)
    .await?;
    sqlx::query(
        "INSERT INTO credentials_universe_vaults (universe_id, vault_id, position) VALUES ($1, $1, 0)",
    )
    .bind(universe_id)
    .execute(&mut **tx)
    .await?;
    if !shared.is_empty() {
        write_shared_list(tx, universe_id, &[], shared).await?;
    }
    Ok(())
}

/// Whether a shared vault already has this id: a universe may not take it.
pub(crate) async fn shared_vault_exists(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    vault_id: Uuid,
) -> Result<bool, PgStoreError> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM credentials_vaults WHERE vault_id = $1 AND universe_id IS NULL)",
    )
    .bind(vault_id)
    .fetch_one(&mut **tx)
    .await?)
}

/// The checks of a list of shared vaults that need no database: no vault
/// twice, and room beside the universe's own vault.
pub(crate) fn validate_shared_list(shared: &[Uuid]) -> Result<(), PgStoreError> {
    if shared.len() >= UNIVERSE_VAULTS_MAX {
        return Err(PgStoreError::TooManyVaults {
            max: UNIVERSE_VAULTS_MAX,
        });
    }
    let mut seen = BTreeSet::new();
    for vault_id in shared {
        if !seen.insert(vault_id) {
            return Err(PgStoreError::InvalidVault {
                message: format!("vault {vault_id} is listed twice"),
            });
        }
    }
    Ok(())
}

/// Every vault of `shared` is a shared vault. Takes a key-share lock on each,
/// so none is deleted before the list that names it commits.
pub(crate) async fn require_shared_vaults(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    shared: &[Uuid],
) -> Result<(), PgStoreError> {
    if shared.is_empty() {
        return Ok(());
    }
    let rows: Vec<(Uuid, bool)> = sqlx::query_as(
        "SELECT vault_id, universe_id IS NULL FROM credentials_vaults WHERE vault_id = ANY($1) FOR KEY SHARE",
    )
    .bind(shared)
    .fetch_all(&mut **tx)
    .await?;
    let found: BTreeMap<Uuid, bool> = rows.into_iter().collect();
    for vault_id in shared {
        match found.get(vault_id) {
            Some(true) => {}
            Some(false) => {
                return Err(PgStoreError::VaultNotShared {
                    vault_id: *vault_id,
                });
            }
            None => {
                return Err(PgStoreError::VaultNotFound {
                    vault: vault_id.to_string(),
                });
            }
        }
    }
    Ok(())
}

/// Remove `removed` from the list and place `shared` at positions 1.. in
/// order. Positions are checked for uniqueness at commit, so vaults that
/// stay may swap places.
async fn write_shared_list(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    universe_id: Uuid,
    removed: &[Uuid],
    shared: &[Uuid],
) -> Result<(), sqlx::Error> {
    sqlx::query("SET CONSTRAINTS credentials_universe_vaults_position_key DEFERRED")
        .execute(&mut **tx)
        .await?;
    if !removed.is_empty() {
        sqlx::query(
            "DELETE FROM credentials_universe_vaults WHERE universe_id = $1 AND vault_id = ANY($2)",
        )
        .bind(universe_id)
        .bind(removed)
        .execute(&mut **tx)
        .await?;
    }
    if !shared.is_empty() {
        let positions: Vec<i32> = (1..=shared.len())
            .map(|position| i32::try_from(position).expect("list is bounded"))
            .collect();
        sqlx::query(
            r#"
            INSERT INTO credentials_universe_vaults (universe_id, vault_id, position)
            SELECT $1, entry.vault_id, entry.position
            FROM UNNEST($2::uuid[], $3::int[]) AS entry (vault_id, position)
            ON CONFLICT (universe_id, vault_id) DO UPDATE SET position = EXCLUDED.position
            "#,
        )
        .bind(universe_id)
        .bind(shared)
        .bind(&positions)
        .execute(&mut **tx)
        .await?;
    }
    sqlx::query("SET CONSTRAINTS credentials_universe_vaults_position_key IMMEDIATE")
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// The records of a universe that name a credential in a vault, described
/// for a refusal: `MCP server tracker`, `MCP server tracker header
/// x-api-key`, `environment e1 variable TOKEN`.
async fn vault_references<'e, E>(
    executor: E,
    universe_id: Uuid,
    vault_id: Uuid,
) -> Result<Vec<String>, PgStoreError>
where
    E: sqlx::PgExecutor<'e>,
{
    let rows: Vec<(String,)> = sqlx::query_as(
        r#"
        SELECT reference FROM (
            SELECT 'MCP server ' || server_id AS reference, 1 AS kind, server_id AS a, '' AS b
            FROM mcp_servers
            WHERE universe_id = $1 AND credential_vault_id = $2
            UNION ALL
            SELECT 'MCP server ' || server_id || ' header ' || name, 2, server_id, name
            FROM mcp_server_headers
            WHERE universe_id = $1 AND credential_vault_id = $2
            UNION ALL
            SELECT 'environment ' || environment_id || ' variable ' || env_name, 3,
                environment_id, env_name
            FROM environment_credentials
            WHERE universe_id = $1 AND source_vault_id = $2
        ) AS references_
        ORDER BY kind, a, b
        "#,
    )
    .bind(universe_id)
    .bind(vault_id)
    .fetch_all(executor)
    .await?;
    Ok(rows.into_iter().map(|(reference,)| reference).collect())
}

async fn read_universe_vaults_in<'e, E>(
    executor: E,
    universe_id: Uuid,
) -> Result<Vec<UniverseVaultEntry>, PgStoreError>
where
    E: sqlx::PgExecutor<'e>,
{
    let rows = sqlx::query(
        r#"
        SELECT l.vault_id, l.position, v.universe_id IS NOT NULL AS own, v.handle, v.display_name
        FROM credentials_universe_vaults l
        JOIN credentials_vaults v ON v.vault_id = l.vault_id
        WHERE l.universe_id = $1
        ORDER BY l.position
        "#,
    )
    .bind(universe_id)
    .fetch_all(executor)
    .await?;
    rows.iter()
        .map(|row| {
            Ok(UniverseVaultEntry {
                vault_id: row.try_get("vault_id")?,
                position: u32::try_from(row.try_get::<i32, _>("position")?).map_err(|_| {
                    PgStoreError::Store {
                        message: "stored vault list position is negative".to_owned(),
                    }
                })?,
                own: row.try_get("own")?,
                handle: row.try_get("handle")?,
                display_name: row.try_get("display_name")?,
            })
        })
        .collect()
}

async fn read_shared_vault<'e, E>(
    executor: E,
    vault_id: Uuid,
    for_update: bool,
) -> Result<Option<VaultRecord>, PgStoreError>
where
    E: sqlx::PgExecutor<'e>,
{
    let lock = if for_update { "FOR UPDATE OF v" } else { "" };
    let query = format!("{VAULT_SELECT} WHERE v.vault_id = $1 AND v.universe_id IS NULL {lock}");
    let row = sqlx::query(sqlx::AssertSqlSafe(query))
        .bind(vault_id)
        .fetch_optional(executor)
        .await?;
    row.as_ref().map(vault_from_row).transpose()
}

async fn read_vault_by_handle<'e, E>(
    executor: E,
    handle: &str,
) -> Result<Option<VaultRecord>, PgStoreError>
where
    E: sqlx::PgExecutor<'e>,
{
    let query = format!("{VAULT_SELECT} WHERE v.handle = $1 AND v.universe_id IS NULL");
    let row = sqlx::query(sqlx::AssertSqlSafe(query))
        .bind(handle)
        .fetch_optional(executor)
        .await?;
    row.as_ref().map(vault_from_row).transpose()
}

fn vault_from_row(row: &sqlx::postgres::PgRow) -> Result<VaultRecord, PgStoreError> {
    Ok(VaultRecord {
        vault_id: row.try_get("vault_id")?,
        handle: row.try_get("handle")?,
        display_name: row.try_get("display_name")?,
        metadata: serde_json::from_value(row.try_get("metadata_json")?)
            .map_err(|error| sqlx::Error::Decode(Box::new(error)))?,
        universes: u64::try_from(row.try_get::<i64, _>("universes")?).unwrap_or(0),
        created_at_ms: row.try_get("created_at_ms")?,
        updated_at_ms: row.try_get("updated_at_ms")?,
    })
}

fn validate_vault_handle(handle: &str) -> Result<(), PgStoreError> {
    if is_valid_universe_handle(handle) {
        Ok(())
    } else {
        Err(PgStoreError::InvalidVault {
            message: format!(
                "vault handle {handle:?} must be a lowercase DNS label that does not read as a UUID"
            ),
        })
    }
}

fn validate_vault_display_name(display_name: Option<&str>) -> Result<(), PgStoreError> {
    match display_name {
        Some(name) if name.is_empty() || name.chars().count() > VAULT_DISPLAY_NAME_MAX_CHARS => {
            Err(PgStoreError::InvalidVault {
                message: format!(
                    "vault display name must be 1 to {VAULT_DISPLAY_NAME_MAX_CHARS} characters"
                ),
            })
        }
        _ => Ok(()),
    }
}

fn validate_vault_metadata(metadata: &BTreeMap<String, String>) -> Result<(), PgStoreError> {
    validate_metadata(metadata).map_err(|message| PgStoreError::InvalidVault { message })
}

fn now_ms() -> Result<i64, PgStoreError> {
    let elapsed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|error| PgStoreError::Store {
            message: error.to_string(),
        })?;
    i64::try_from(elapsed.as_millis()).map_err(|_| PgStoreError::Store {
        message: "clock is past the representable range".to_owned(),
    })
}

fn foreign_key_constraint(error: &sqlx::Error) -> Option<&str> {
    let database = error.as_database_error()?;
    if database.code().as_deref() != Some("23503") {
        return None;
    }
    database.constraint()
}

fn unique_constraint(error: &sqlx::Error) -> Option<&str> {
    let database = error.as_database_error()?;
    if database.code().as_deref() != Some("23505") {
        return None;
    }
    database.constraint()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_list_holds_seven_shared_vaults_each_once() {
        let vaults: Vec<Uuid> = (1..=7).map(Uuid::from_u128).collect();
        validate_shared_list(&vaults).expect("seven shared vaults beside the own one");
        validate_shared_list(&[]).expect("only the own vault");

        let mut too_many = vaults.clone();
        too_many.push(Uuid::from_u128(8));
        assert!(matches!(
            validate_shared_list(&too_many),
            Err(PgStoreError::TooManyVaults {
                max: UNIVERSE_VAULTS_MAX
            })
        ));

        assert!(matches!(
            validate_shared_list(&[Uuid::from_u128(1), Uuid::from_u128(1)]),
            Err(PgStoreError::InvalidVault { .. })
        ));
    }

    #[test]
    fn vault_handles_and_names_follow_universe_rules() {
        validate_vault_handle("research-shared").expect("a DNS label");
        for handle in ["", "Research", "-a", &Uuid::from_u128(1).to_string()] {
            assert!(
                matches!(
                    validate_vault_handle(handle),
                    Err(PgStoreError::InvalidVault { .. })
                ),
                "{handle}"
            );
        }
        validate_vault_display_name(None).expect("no name");
        validate_vault_display_name(Some("Research")).expect("a name");
        validate_vault_display_name(Some(&"é".repeat(VAULT_DISPLAY_NAME_MAX_CHARS)))
            .expect("the limit counts characters");
        for name in ["", &"x".repeat(VAULT_DISPLAY_NAME_MAX_CHARS + 1)] {
            assert!(matches!(
                validate_vault_display_name(Some(name)),
                Err(PgStoreError::InvalidVault { .. })
            ));
        }
        assert!(matches!(
            validate_vault_metadata(&BTreeMap::from([("lightspeed.x".into(), "y".into())])),
            Err(PgStoreError::InvalidVault { .. })
        ));
    }

    #[test]
    fn a_shared_vault_keeps_provider_keys_from_machines_by_default() {
        assert!(VaultKind::Own.provider_bindable_default());
        assert!(!VaultKind::Shared.provider_bindable_default());
    }

    #[test]
    fn reference_constraints_are_the_migrated_ones() {
        for constraint in REFERENCE_VAULT_FKS {
            assert!(
                crate::migrations::migrated_constraint_exists(constraint),
                "{constraint}"
            );
        }
    }

    #[test]
    fn the_handle_check_matches_the_universe_handle_check() {
        let sql = crate::CREDENTIAL_VAULTS_SCHEMA_SQL;
        for fragment in [
            "handle ~ '^[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?$'",
            "handle !~ '^[0-9a-f]{32}$'",
            "handle !~ '^[0-9a-f]{8}-([0-9a-f]{4}-){3}[0-9a-f]{12}$'",
        ] {
            assert!(sql.contains(fragment), "{fragment}");
            assert!(crate::CORE_SCHEMA_SQL.contains(fragment), "{fragment}");
        }
        assert!(sql.contains(VAULT_HANDLE_KEY));
    }
}
