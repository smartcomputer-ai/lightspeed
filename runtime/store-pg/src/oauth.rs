//! OAuth renewal settings and the per-credential refresh lock.
//!
//! Tables never hold secret values: client secrets live in
//! `credentials_secrets`. The refresh lock is a Postgres transaction-scoped
//! advisory lock keyed by vault and credential, so refresh single-flight holds
//! across worker processes and across the universes that share a vault.

// Formatted SQL uses internal schema fragments; request values use bind parameters.
use async_trait::async_trait;
use credentials::{
    CreateOAuthClientRecord, CredentialId, CredentialLockGuard, CredentialRefreshLock,
    CredentialRegistryError, OAuthClientId, OAuthClientRecord, OAuthClientStore, SecretId,
    TokenEndpointAuthMethod,
};
use sqlx::Row;

use crate::PgStore;
use crate::credentials::{
    credential_sql_error, credential_store_error, provider_kind_from_str, provider_kind_to_str,
};

const OAUTH_CLIENT_COLUMNS: &str = r#"
    client_id,
    provider_id,
    provider_kind,
    display_name,
    authorization_endpoint,
    token_endpoint,
    remote_client_id,
    client_secret_secret_id,
    token_endpoint_auth_method,
    scopes_default,
    audience,
    authorization_server_issuer,
    authorization_response_iss_parameter_supported,
    authorization_server_scopes_supported,
    created_at_ms,
    updated_at_ms
"#;

#[async_trait]
impl OAuthClientStore for PgStore {
    async fn create_oauth_client(
        &self,
        record: CreateOAuthClientRecord,
    ) -> Result<OAuthClientRecord, CredentialRegistryError> {
        self.require_active_vault()
            .await
            .map_err(|error| credential_store_error("ensure vault", error))?;
        let record = record.into_record();
        record.validate()?;
        let query = format!(
            r#"
            INSERT INTO credentials_clients (
                vault_id,
                client_id,
                provider_id,
                provider_kind,
                display_name,
                authorization_endpoint,
                token_endpoint,
                remote_client_id,
                client_secret_secret_id,
                token_endpoint_auth_method,
                scopes_default,
                audience,
                authorization_server_issuer,
                authorization_response_iss_parameter_supported,
                authorization_server_scopes_supported,
                created_at_ms,
                updated_at_ms
            )
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $16)
            ON CONFLICT (vault_id, client_id) DO NOTHING
            RETURNING {OAUTH_CLIENT_COLUMNS}
            "#
        );
        let row = sqlx::query(sqlx::AssertSqlSafe(query))
            .bind(self.config.vault_id)
            .bind(record.client_id.as_str())
            .bind(&record.provider_id)
            .bind(provider_kind_to_str(record.provider_kind))
            .bind(record.display_name.as_deref())
            .bind(&record.authorization_endpoint)
            .bind(&record.token_endpoint)
            .bind(&record.remote_client_id)
            .bind(record.client_secret.as_ref().map(SecretId::as_str))
            .bind(token_endpoint_auth_method_to_str(
                record.token_endpoint_auth_method,
            ))
            .bind(&record.scopes_default)
            .bind(record.audience.as_deref())
            .bind(record.authorization_server_issuer.as_deref())
            .bind(record.authorization_response_iss_parameter_supported)
            .bind(&record.authorization_server_scopes_supported)
            .bind(record.created_at_ms)
            .fetch_optional(&self.pool)
            .await
            .map_err(|error| credential_sql_error("create oauth client", error))?;

        let Some(row) = row else {
            return Err(CredentialRegistryError::ClientAlreadyExists {
                client_id: record.client_id,
            });
        };
        oauth_client_from_row(&row)
    }

    async fn read_oauth_client(
        &self,
        client_id: &OAuthClientId,
    ) -> Result<OAuthClientRecord, CredentialRegistryError> {
        let query = format!(
            r#"
            SELECT {OAUTH_CLIENT_COLUMNS}
            FROM credentials_clients
            WHERE vault_id = $1 AND client_id = $2
            "#
        );
        let row = sqlx::query(sqlx::AssertSqlSafe(query))
            .bind(self.config.vault_id)
            .bind(client_id.as_str())
            .fetch_optional(&self.pool)
            .await
            .map_err(|error| credential_sql_error("read oauth client", error))?;

        let Some(row) = row else {
            return Err(CredentialRegistryError::ClientNotFound {
                client_id: client_id.clone(),
            });
        };
        oauth_client_from_row(&row)
    }

    async fn list_oauth_clients(&self) -> Result<Vec<OAuthClientRecord>, CredentialRegistryError> {
        let query = format!(
            r#"
            SELECT {OAUTH_CLIENT_COLUMNS}
            FROM credentials_clients
            WHERE vault_id = $1
            ORDER BY client_id
            "#
        );
        let rows = sqlx::query(sqlx::AssertSqlSafe(query))
            .bind(self.config.vault_id)
            .fetch_all(&self.pool)
            .await
            .map_err(|error| credential_sql_error("list oauth clients", error))?;
        rows.iter().map(oauth_client_from_row).collect()
    }

    async fn delete_oauth_client(
        &self,
        client_id: &OAuthClientId,
    ) -> Result<OAuthClientRecord, CredentialRegistryError> {
        let query = format!(
            r#"
            DELETE FROM credentials_clients
            WHERE vault_id = $1 AND client_id = $2
            RETURNING {OAUTH_CLIENT_COLUMNS}
            "#
        );
        let row = sqlx::query(sqlx::AssertSqlSafe(query))
            .bind(self.config.vault_id)
            .bind(client_id.as_str())
            .fetch_optional(&self.pool)
            .await
            .map_err(|error| credential_sql_error("delete oauth client", error))?;

        let Some(row) = row else {
            return Err(CredentialRegistryError::ClientNotFound {
                client_id: client_id.clone(),
            });
        };
        oauth_client_from_row(&row)
    }
}

#[async_trait]
impl CredentialRefreshLock for PgStore {
    async fn lock_credential(
        &self,
        credential_id: &CredentialId,
    ) -> Result<CredentialLockGuard, CredentialRegistryError> {
        let mut tx =
            self.pool.begin().await.map_err(|error| {
                credential_sql_error("begin credential lock transaction", error)
            })?;
        // Transaction-scoped advisory lock: released when the guarded
        // transaction ends (rollback on guard drop).
        sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1), hashtext($2))")
            .bind(self.config.vault_id.to_string())
            .bind(credential_id.as_str())
            .execute(&mut *tx)
            .await
            .map_err(|error| credential_sql_error("acquire credential advisory lock", error))?;
        Ok(CredentialLockGuard::new(tx))
    }
}

fn token_endpoint_auth_method_to_str(value: TokenEndpointAuthMethod) -> &'static str {
    match value {
        TokenEndpointAuthMethod::ClientSecretBasic => "client_secret_basic",
        TokenEndpointAuthMethod::ClientSecretPost => "client_secret_post",
        TokenEndpointAuthMethod::None => "none",
    }
}

fn token_endpoint_auth_method_from_str(
    value: &str,
) -> Result<TokenEndpointAuthMethod, CredentialRegistryError> {
    match value {
        "client_secret_basic" => Ok(TokenEndpointAuthMethod::ClientSecretBasic),
        "client_secret_post" => Ok(TokenEndpointAuthMethod::ClientSecretPost),
        "none" => Ok(TokenEndpointAuthMethod::None),
        other => Err(CredentialRegistryError::Store {
            message: format!("unsupported token endpoint auth method '{other}'"),
        }),
    }
}

fn oauth_client_from_row(
    row: &sqlx::postgres::PgRow,
) -> Result<OAuthClientRecord, CredentialRegistryError> {
    let client_id: String = row
        .try_get("client_id")
        .map_err(|error| credential_sql_error("decode oauth client id", error))?;
    let provider_kind: String = row
        .try_get("provider_kind")
        .map_err(|error| credential_sql_error("decode oauth client provider kind", error))?;
    let client_secret_secret_id: Option<String> = row
        .try_get("client_secret_secret_id")
        .map_err(|error| credential_sql_error("decode oauth client secret id", error))?;
    let token_endpoint_auth_method: String = row
        .try_get("token_endpoint_auth_method")
        .map_err(|error| credential_sql_error("decode oauth client auth method", error))?;

    let record = OAuthClientRecord {
        client_id: OAuthClientId::try_new(client_id).map_err(|error| {
            CredentialRegistryError::Store {
                message: format!("decode oauth client id: {error}"),
            }
        })?,
        provider_id: row
            .try_get("provider_id")
            .map_err(|error| credential_sql_error("decode oauth client provider id", error))?,
        provider_kind: provider_kind_from_str(&provider_kind)?,
        display_name: row
            .try_get("display_name")
            .map_err(|error| credential_sql_error("decode oauth client display name", error))?,
        authorization_endpoint: row.try_get("authorization_endpoint").map_err(|error| {
            credential_sql_error("decode oauth client authorization endpoint", error)
        })?,
        token_endpoint: row
            .try_get("token_endpoint")
            .map_err(|error| credential_sql_error("decode oauth client token endpoint", error))?,
        remote_client_id: row
            .try_get("remote_client_id")
            .map_err(|error| credential_sql_error("decode oauth client remote id", error))?,
        client_secret: client_secret_secret_id
            .map(SecretId::try_new)
            .transpose()
            .map_err(|error| CredentialRegistryError::Store {
                message: format!("decode oauth client secret id: {error}"),
            })?,
        token_endpoint_auth_method: token_endpoint_auth_method_from_str(
            &token_endpoint_auth_method,
        )?,
        scopes_default: row
            .try_get("scopes_default")
            .map_err(|error| credential_sql_error("decode oauth client scopes", error))?,
        audience: row
            .try_get("audience")
            .map_err(|error| credential_sql_error("decode oauth client audience", error))?,
        authorization_server_issuer: row
            .try_get("authorization_server_issuer")
            .map_err(|error| credential_sql_error("decode oauth client issuer", error))?,
        authorization_response_iss_parameter_supported: row
            .try_get("authorization_response_iss_parameter_supported")
            .map_err(|error| credential_sql_error("decode oauth client issuer support", error))?,
        authorization_server_scopes_supported: row
            .try_get("authorization_server_scopes_supported")
            .map_err(|error| credential_sql_error("decode oauth client supported scopes", error))?,
        created_at_ms: row
            .try_get("created_at_ms")
            .map_err(|error| credential_sql_error("decode oauth client created_at_ms", error))?,
        updated_at_ms: row
            .try_get("updated_at_ms")
            .map_err(|error| credential_sql_error("decode oauth client updated_at_ms", error))?,
    };
    record.validate()?;
    Ok(record)
}
