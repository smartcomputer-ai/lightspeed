//! Encrypted secret storage and credential grant records.
//!
//! Secret values are sealed with AES-256-GCM before insertion. The AAD binds
//! each ciphertext to its universe, secret id, and secret kind, so rows cannot
//! be swapped or relabeled without failing decryption. Plaintext exists only
//! inside [`credentials::SecretValue`] wrappers in adapter memory.

// Formatted SQL uses internal schema fragments; request values use bind parameters.
use ::credentials::{
    CreateCredentialGrantRecord, CredentialGrantExposure, CredentialGrantId, CredentialGrantRecord,
    CredentialGrantStatus, CredentialGrantStore, CredentialGrantTokenRefresh,
    CredentialProviderKind, CredentialRegistryError, ListCredentialGrants, OAuthClientId,
    PutSecretRecord, SecretId, SecretRecordMeta, SecretStore, SecretValue, TokenCredentialUpdate,
};
use aes_gcm::aead::{Aead, Payload};
use aes_gcm::{Aes256Gcm, KeyInit, Nonce};
use api::Attribution;
use async_trait::async_trait;
use rand::TryRng;
use sqlx::Row;

use crate::PgStore;

pub(crate) const LOCAL_KEY_ID: &str = "local-v1";
const NONCE_LEN: usize = 12;

impl PgStore {
    pub(crate) fn secrets_cipher(
        &self,
    ) -> Result<(Aes256Gcm, &'static str), CredentialRegistryError> {
        let Some(key) = &self.config.secrets_master_key else {
            return Err(CredentialRegistryError::Store {
                message: "secrets master key is not configured; set LIGHTSPEED_SECRETS_MASTER_KEY"
                    .to_owned(),
            });
        };
        Ok((
            Aes256Gcm::new_from_slice(key.bytes()).expect("32-byte master key"),
            LOCAL_KEY_ID,
        ))
    }

    fn secret_aad(&self, secret_id: &SecretId, secret_kind: &str) -> Vec<u8> {
        format!(
            "{}/{}/{}",
            self.config.universe_id,
            secret_id.as_str(),
            secret_kind
        )
        .into_bytes()
    }
}

pub(crate) fn seal_secret(
    cipher: &Aes256Gcm,
    aad: &[u8],
    value: &SecretValue,
) -> Result<(Vec<u8>, Vec<u8>), CredentialRegistryError> {
    let mut nonce = [0u8; NONCE_LEN];
    rand::rngs::SysRng
        .try_fill_bytes(&mut nonce)
        .expect("OS random source unavailable");
    let ciphertext = cipher
        .encrypt(
            &nonce.into(),
            Payload {
                msg: value.expose().as_bytes(),
                aad,
            },
        )
        .map_err(|_| CredentialRegistryError::Store {
            message: "secret encryption failed".to_owned(),
        })?;
    Ok((nonce.to_vec(), ciphertext))
}

pub(crate) fn open_secret(
    cipher: &Aes256Gcm,
    aad: &[u8],
    nonce: &[u8],
    ciphertext: &[u8],
) -> Result<SecretValue, CredentialRegistryError> {
    if nonce.len() != NONCE_LEN {
        return Err(CredentialRegistryError::Store {
            message: format!("stored secret nonce has invalid length {}", nonce.len()),
        });
    }
    let plaintext = cipher
        .decrypt(
            &Nonce::try_from(nonce).expect("nonce length validated"),
            Payload {
                msg: ciphertext,
                aad,
            },
        )
        .map_err(|_| CredentialRegistryError::Store {
            message: "secret decryption failed; wrong master key or tampered record".to_owned(),
        })?;
    let value = String::from_utf8(plaintext).map_err(|_| CredentialRegistryError::Store {
        message: "decrypted secret is not valid UTF-8".to_owned(),
    })?;
    Ok(SecretValue::new(value))
}

#[async_trait]
impl SecretStore for PgStore {
    async fn put_secret(
        &self,
        record: PutSecretRecord,
    ) -> Result<SecretRecordMeta, CredentialRegistryError> {
        record.validate()?;
        self.require_active_universe()
            .await
            .map_err(|error| credential_store_error("ensure universe", error))?;
        let (cipher, key_id) = self.secrets_cipher()?;
        let aad = self.secret_aad(&record.secret_id, &record.secret_kind);
        let (nonce, ciphertext) = seal_secret(&cipher, &aad, &record.value)?;

        let row = sqlx::query(
            r#"
            INSERT INTO credentials_secrets (
                universe_id,
                secret_id,
                secret_kind,
                key_id,
                nonce,
                ciphertext,
                created_at_ms,
                updated_at_ms
            )
            VALUES ($1, $2, $3, $4, $5, $6, $7, $7)
            ON CONFLICT (universe_id, secret_id) DO NOTHING
            RETURNING secret_id, secret_kind, created_at_ms, updated_at_ms
            "#,
        )
        .bind(self.config.universe_id)
        .bind(record.secret_id.as_str())
        .bind(&record.secret_kind)
        .bind(key_id)
        .bind(&nonce)
        .bind(&ciphertext)
        .bind(record.created_at_ms)
        .fetch_optional(&self.pool)
        .await
        .map_err(|error| credential_sql_error("put secret", error))?;

        let Some(row) = row else {
            return Err(CredentialRegistryError::SecretAlreadyExists {
                secret_id: record.secret_id,
            });
        };
        secret_meta_from_row(&row)
    }

    async fn read_secret(
        &self,
        secret_id: &SecretId,
    ) -> Result<(SecretRecordMeta, SecretValue), CredentialRegistryError> {
        let (cipher, _) = self.secrets_cipher()?;
        let row = sqlx::query(
            r#"
            SELECT secret_id, secret_kind, key_id, nonce, ciphertext, created_at_ms, updated_at_ms
            FROM credentials_secrets
            WHERE universe_id = $1 AND secret_id = $2
            "#,
        )
        .bind(self.config.universe_id)
        .bind(secret_id.as_str())
        .fetch_optional(&self.pool)
        .await
        .map_err(|error| credential_sql_error("read secret", error))?;

        let Some(row) = row else {
            return Err(CredentialRegistryError::SecretNotFound {
                secret_id: secret_id.clone(),
            });
        };
        let key_id: String = row
            .try_get("key_id")
            .map_err(|error| credential_sql_error("decode secret key id", error))?;
        if key_id != LOCAL_KEY_ID {
            return Err(CredentialRegistryError::Store {
                message: format!("unsupported secret key id '{key_id}'"),
            });
        }
        let meta = secret_meta_from_row(&row)?;
        let nonce: Vec<u8> = row
            .try_get("nonce")
            .map_err(|error| credential_sql_error("decode secret nonce", error))?;
        let ciphertext: Vec<u8> = row
            .try_get("ciphertext")
            .map_err(|error| credential_sql_error("decode secret ciphertext", error))?;
        let aad = self.secret_aad(&meta.secret_id, &meta.secret_kind);
        let value = open_secret(&cipher, &aad, &nonce, &ciphertext)?;
        Ok((meta, value))
    }

    async fn delete_secret(&self, secret_id: &SecretId) -> Result<(), CredentialRegistryError> {
        let result = sqlx::query(
            r#"
            DELETE FROM credentials_secrets
            WHERE universe_id = $1 AND secret_id = $2
            "#,
        )
        .bind(self.config.universe_id)
        .bind(secret_id.as_str())
        .execute(&self.pool)
        .await
        .map_err(|error| credential_sql_error("delete secret", error))?;
        if result.rows_affected() == 0 {
            return Err(CredentialRegistryError::SecretNotFound {
                secret_id: secret_id.clone(),
            });
        }
        Ok(())
    }
}

const GRANT_COLUMNS: &str = r#"
    grant_id,
    provider_id,
    provider_kind,
    exposure,
    created_by,
    display_name,
    subject_hint,
    scopes,
    audience,
    access_token_secret_id,
    refresh_token_secret_id,
    oauth_client_id,
    expires_at_ms,
    status,
    metadata_json,
    last_leased_at_ms,
    lease_count,
    created_at_ms,
    updated_at_ms
"#;

#[async_trait]
impl CredentialGrantStore for PgStore {
    async fn create_grant(
        &self,
        record: CreateCredentialGrantRecord,
    ) -> Result<CredentialGrantRecord, CredentialRegistryError> {
        self.require_active_universe()
            .await
            .map_err(|error| credential_store_error("ensure universe", error))?;
        let record = record.into_record();
        record.validate()?;
        let query = format!(
            r#"
            INSERT INTO credentials_grants (
                universe_id,
                grant_id,
                provider_id,
                provider_kind,
                exposure,
                created_by,
                display_name,
                subject_hint,
                scopes,
                audience,
                access_token_secret_id,
                refresh_token_secret_id,
                oauth_client_id,
                expires_at_ms,
                status,
                metadata_json,
                last_leased_at_ms,
                lease_count,
                created_at_ms,
                updated_at_ms
            )
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19, $19)
            ON CONFLICT (universe_id, grant_id) DO NOTHING
            RETURNING {GRANT_COLUMNS}
            "#
        );
        let row = sqlx::query(sqlx::AssertSqlSafe(query))
            .bind(self.config.universe_id)
            .bind(record.grant_id.as_str())
            .bind(&record.provider_id)
            .bind(provider_kind_to_str(record.provider_kind))
            .bind(grant_exposure_to_str(record.exposure))
            .bind(sqlx::types::Json(&record.created_by))
            .bind(record.display_name.as_deref())
            .bind(record.subject_hint.as_deref())
            .bind(&record.scopes)
            .bind(record.audience.as_deref())
            .bind(record.access_token_secret.as_ref().map(SecretId::as_str))
            .bind(record.refresh_token_secret.as_ref().map(SecretId::as_str))
            .bind(record.oauth_client.as_ref().map(OAuthClientId::as_str))
            .bind(record.expires_at_ms)
            .bind(grant_status_to_str(record.status))
            .bind(&record.metadata)
            .bind(record.last_leased_at_ms)
            .bind(i64::try_from(record.lease_count).map_err(|_| {
                CredentialRegistryError::Store {
                    message: "credential grant lease count exceeds PostgreSQL bigint".to_owned(),
                }
            })?)
            .bind(record.created_at_ms)
            .fetch_optional(&self.pool)
            .await
            .map_err(|error| credential_sql_error("create credential grant", error))?;

        let Some(row) = row else {
            return Err(CredentialRegistryError::GrantAlreadyExists {
                grant_id: record.grant_id,
            });
        };
        grant_record_from_row(&row)
    }

    async fn read_grant(
        &self,
        grant_id: &CredentialGrantId,
    ) -> Result<CredentialGrantRecord, CredentialRegistryError> {
        let query = format!(
            r#"
            SELECT {GRANT_COLUMNS}
            FROM credentials_grants
            WHERE universe_id = $1 AND grant_id = $2
            "#
        );
        let row = sqlx::query(sqlx::AssertSqlSafe(query))
            .bind(self.config.universe_id)
            .bind(grant_id.as_str())
            .fetch_optional(&self.pool)
            .await
            .map_err(|error| credential_sql_error("read credential grant", error))?;

        let Some(row) = row else {
            return Err(CredentialRegistryError::GrantNotFound {
                grant_id: grant_id.clone(),
            });
        };
        grant_record_from_row(&row)
    }

    async fn list_grants(
        &self,
        request: ListCredentialGrants,
    ) -> Result<Vec<CredentialGrantRecord>, CredentialRegistryError> {
        let rows = match request.status {
            Some(status) => {
                let query = format!(
                    r#"
                    SELECT {GRANT_COLUMNS}
                    FROM credentials_grants
                    WHERE universe_id = $1 AND status = $2
                    ORDER BY grant_id
                    "#
                );
                sqlx::query(sqlx::AssertSqlSafe(query))
                    .bind(self.config.universe_id)
                    .bind(grant_status_to_str(status))
                    .fetch_all(&self.pool)
                    .await
            }
            None => {
                let query = format!(
                    r#"
                    SELECT {GRANT_COLUMNS}
                    FROM credentials_grants
                    WHERE universe_id = $1
                    ORDER BY grant_id
                    "#
                );
                sqlx::query(sqlx::AssertSqlSafe(query))
                    .bind(self.config.universe_id)
                    .fetch_all(&self.pool)
                    .await
            }
        }
        .map_err(|error| credential_sql_error("list credential grants", error))?;

        rows.iter().map(grant_record_from_row).collect()
    }

    async fn update_grant_status(
        &self,
        grant_id: &CredentialGrantId,
        status: CredentialGrantStatus,
        updated_at_ms: i64,
    ) -> Result<CredentialGrantRecord, CredentialRegistryError> {
        let query = format!(
            r#"
            UPDATE credentials_grants
            SET status = $3, updated_at_ms = $4
            WHERE universe_id = $1 AND grant_id = $2
            RETURNING {GRANT_COLUMNS}
            "#
        );
        let row = sqlx::query(sqlx::AssertSqlSafe(query))
            .bind(self.config.universe_id)
            .bind(grant_id.as_str())
            .bind(grant_status_to_str(status))
            .bind(updated_at_ms)
            .fetch_optional(&self.pool)
            .await
            .map_err(|error| credential_sql_error("update credential grant status", error))?;

        let Some(row) = row else {
            return Err(CredentialRegistryError::GrantNotFound {
                grant_id: grant_id.clone(),
            });
        };
        grant_record_from_row(&row)
    }

    async fn record_grant_refresh(
        &self,
        grant_id: &CredentialGrantId,
        refresh: CredentialGrantTokenRefresh,
    ) -> Result<CredentialGrantRecord, CredentialRegistryError> {
        let query = format!(
            r#"
            UPDATE credentials_grants
            SET access_token_secret_id = $3,
                refresh_token_secret_id = COALESCE($4, refresh_token_secret_id),
                expires_at_ms = $5,
                updated_at_ms = $6
            WHERE universe_id = $1 AND grant_id = $2
            RETURNING {GRANT_COLUMNS}
            "#
        );
        let row = sqlx::query(sqlx::AssertSqlSafe(query))
            .bind(self.config.universe_id)
            .bind(grant_id.as_str())
            .bind(refresh.access_token_secret.as_str())
            .bind(refresh.refresh_token_secret.as_ref().map(SecretId::as_str))
            .bind(refresh.expires_at_ms)
            .bind(refresh.updated_at_ms)
            .fetch_optional(&self.pool)
            .await
            .map_err(|error| credential_sql_error("record credential grant refresh", error))?;

        let Some(row) = row else {
            return Err(CredentialRegistryError::GrantNotFound {
                grant_id: grant_id.clone(),
            });
        };
        grant_record_from_row(&row)
    }

    async fn update_token_credential(
        &self,
        grant_id: &CredentialGrantId,
        expected: Option<&SecretId>,
        update: TokenCredentialUpdate,
    ) -> Result<Option<CredentialGrantRecord>, CredentialRegistryError> {
        // `IS NOT DISTINCT FROM` so a credential without a value is matched
        // by an expected `None`.
        let query = format!(
            r#"
            UPDATE credentials_grants
            SET access_token_secret_id = $4,
                display_name = $5,
                subject_hint = $6,
                scopes = $7,
                audience = $8,
                metadata_json = $9,
                expires_at_ms = $10,
                updated_at_ms = GREATEST(updated_at_ms, $11)
            WHERE universe_id = $1 AND grant_id = $2
                AND access_token_secret_id IS NOT DISTINCT FROM $3
            RETURNING {GRANT_COLUMNS}
            "#
        );
        let row = sqlx::query(sqlx::AssertSqlSafe(query))
            .bind(self.config.universe_id)
            .bind(grant_id.as_str())
            .bind(expected.map(SecretId::as_str))
            .bind(update.access_token_secret.as_ref().map(SecretId::as_str))
            .bind(update.display_name.as_deref())
            .bind(update.subject_hint.as_deref())
            .bind(&update.scopes)
            .bind(update.audience.as_deref())
            .bind(&update.metadata)
            .bind(update.expires_at_ms)
            .bind(update.updated_at_ms)
            .fetch_optional(&self.pool)
            .await
            .map_err(|error| credential_sql_error("update token credential", error))?;
        match row {
            Some(row) => grant_record_from_row(&row).map(Some),
            None => {
                // Distinguish a lost race from a missing grant.
                self.read_grant(grant_id).await?;
                Ok(None)
            }
        }
    }

    async fn record_grant_lease(
        &self,
        grant_id: &CredentialGrantId,
        leased_at_ms: i64,
    ) -> Result<CredentialGrantRecord, CredentialRegistryError> {
        let query = format!(
            r#"
            UPDATE credentials_grants
            SET last_leased_at_ms = $3,
                lease_count = lease_count + 1
            WHERE universe_id = $1 AND grant_id = $2
            RETURNING {GRANT_COLUMNS}
            "#
        );
        let row = sqlx::query(sqlx::AssertSqlSafe(query))
            .bind(self.config.universe_id)
            .bind(grant_id.as_str())
            .bind(leased_at_ms)
            .fetch_optional(&self.pool)
            .await
            .map_err(|error| credential_sql_error("record credential grant lease", error))?;

        let Some(row) = row else {
            return Err(CredentialRegistryError::GrantNotFound {
                grant_id: grant_id.clone(),
            });
        };
        grant_record_from_row(&row)
    }

    async fn record_grant_mint_expiry(
        &self,
        grant_id: &CredentialGrantId,
        expires_at_ms: i64,
        updated_at_ms: i64,
    ) -> Result<CredentialGrantRecord, CredentialRegistryError> {
        let query = format!(
            r#"
            UPDATE credentials_grants
            SET expires_at_ms = $3,
                updated_at_ms = $4
            WHERE universe_id = $1 AND grant_id = $2
            RETURNING {GRANT_COLUMNS}
            "#
        );
        let row = sqlx::query(sqlx::AssertSqlSafe(query))
            .bind(self.config.universe_id)
            .bind(grant_id.as_str())
            .bind(expires_at_ms)
            .bind(updated_at_ms)
            .fetch_optional(&self.pool)
            .await
            .map_err(|error| credential_sql_error("record credential grant mint expiry", error))?;

        let Some(row) = row else {
            return Err(CredentialRegistryError::GrantNotFound {
                grant_id: grant_id.clone(),
            });
        };
        grant_record_from_row(&row)
    }

    async fn delete_grant(
        &self,
        grant_id: &CredentialGrantId,
    ) -> Result<CredentialGrantRecord, CredentialRegistryError> {
        let query = format!(
            r#"
            DELETE FROM credentials_grants
            WHERE universe_id = $1 AND grant_id = $2
            RETURNING {GRANT_COLUMNS}
            "#
        );
        let row = sqlx::query(sqlx::AssertSqlSafe(query))
            .bind(self.config.universe_id)
            .bind(grant_id.as_str())
            .fetch_optional(&self.pool)
            .await
            .map_err(|error| credential_sql_error("delete credential grant", error))?;

        let Some(row) = row else {
            return Err(CredentialRegistryError::GrantNotFound {
                grant_id: grant_id.clone(),
            });
        };
        grant_record_from_row(&row)
    }
}

fn secret_meta_from_row(
    row: &sqlx::postgres::PgRow,
) -> Result<SecretRecordMeta, CredentialRegistryError> {
    let secret_id: String = row
        .try_get("secret_id")
        .map_err(|error| credential_sql_error("decode secret id", error))?;
    Ok(SecretRecordMeta {
        secret_id: SecretId::try_new(secret_id).map_err(|error| {
            CredentialRegistryError::Store {
                message: format!("decode secret id: {error}"),
            }
        })?,
        secret_kind: row
            .try_get("secret_kind")
            .map_err(|error| credential_sql_error("decode secret kind", error))?,
        created_at_ms: row
            .try_get("created_at_ms")
            .map_err(|error| credential_sql_error("decode secret created_at_ms", error))?,
        updated_at_ms: row
            .try_get("updated_at_ms")
            .map_err(|error| credential_sql_error("decode secret updated_at_ms", error))?,
    })
}

fn grant_record_from_row(
    row: &sqlx::postgres::PgRow,
) -> Result<CredentialGrantRecord, CredentialRegistryError> {
    let grant_id: String = row
        .try_get("grant_id")
        .map_err(|error| credential_sql_error("decode grant id", error))?;
    let provider_kind: String = row
        .try_get("provider_kind")
        .map_err(|error| credential_sql_error("decode grant provider kind", error))?;
    let exposure: String = row
        .try_get("exposure")
        .map_err(|error| credential_sql_error("decode grant exposure", error))?;
    let status: String = row
        .try_get("status")
        .map_err(|error| credential_sql_error("decode grant status", error))?;
    let access_token_secret_id: Option<String> = row
        .try_get("access_token_secret_id")
        .map_err(|error| credential_sql_error("decode grant access token secret id", error))?;
    let refresh_token_secret_id: Option<String> = row
        .try_get("refresh_token_secret_id")
        .map_err(|error| credential_sql_error("decode grant refresh token secret id", error))?;
    let oauth_client_id: Option<String> = row
        .try_get("oauth_client_id")
        .map_err(|error| credential_sql_error("decode grant oauth client id", error))?;

    let record = CredentialGrantRecord {
        grant_id: CredentialGrantId::try_new(grant_id).map_err(|error| {
            CredentialRegistryError::Store {
                message: format!("decode grant id: {error}"),
            }
        })?,
        provider_id: row
            .try_get("provider_id")
            .map_err(|error| credential_sql_error("decode grant provider id", error))?,
        provider_kind: provider_kind_from_str(&provider_kind)?,
        exposure: grant_exposure_from_str(&exposure)?,
        created_by: row
            .try_get::<sqlx::types::Json<Attribution>, _>("created_by")
            .map_err(|error| credential_sql_error("decode grant creator", error))?
            .0,
        display_name: row
            .try_get("display_name")
            .map_err(|error| credential_sql_error("decode grant display name", error))?,
        subject_hint: row
            .try_get("subject_hint")
            .map_err(|error| credential_sql_error("decode grant subject hint", error))?,
        scopes: row
            .try_get("scopes")
            .map_err(|error| credential_sql_error("decode grant scopes", error))?,
        audience: row
            .try_get("audience")
            .map_err(|error| credential_sql_error("decode grant audience", error))?,
        access_token_secret: access_token_secret_id
            .map(SecretId::try_new)
            .transpose()
            .map_err(|error| CredentialRegistryError::Store {
                message: format!("decode grant access token secret id: {error}"),
            })?,
        refresh_token_secret: refresh_token_secret_id
            .map(SecretId::try_new)
            .transpose()
            .map_err(|error| CredentialRegistryError::Store {
                message: format!("decode grant refresh token secret id: {error}"),
            })?,
        oauth_client: oauth_client_id
            .map(OAuthClientId::try_new)
            .transpose()
            .map_err(|error| CredentialRegistryError::Store {
                message: format!("decode grant oauth client id: {error}"),
            })?,
        expires_at_ms: row
            .try_get("expires_at_ms")
            .map_err(|error| credential_sql_error("decode grant expires_at_ms", error))?,
        status: grant_status_from_str(&status)?,
        metadata: row
            .try_get("metadata_json")
            .map_err(|error| credential_sql_error("decode grant metadata", error))?,
        last_leased_at_ms: row
            .try_get("last_leased_at_ms")
            .map_err(|error| credential_sql_error("decode grant last_leased_at_ms", error))?,
        lease_count: u64::try_from(
            row.try_get::<i64, _>("lease_count")
                .map_err(|error| credential_sql_error("decode grant lease_count", error))?,
        )
        .map_err(|_| CredentialRegistryError::Store {
            message: "stored credential grant lease_count is negative".to_owned(),
        })?,
        created_at_ms: row
            .try_get("created_at_ms")
            .map_err(|error| credential_sql_error("decode grant created_at_ms", error))?,
        updated_at_ms: row
            .try_get("updated_at_ms")
            .map_err(|error| credential_sql_error("decode grant updated_at_ms", error))?,
    };
    record.validate()?;
    Ok(record)
}

pub(crate) fn provider_kind_to_str(value: CredentialProviderKind) -> &'static str {
    match value {
        CredentialProviderKind::StaticToken => "static_token",
        CredentialProviderKind::McpOAuth => "mcp_oauth",
        CredentialProviderKind::GitHubApp => "github_app",
        CredentialProviderKind::CustomOAuth => "custom_oauth",
        CredentialProviderKind::ModelApiKey => "model_api_key",
        CredentialProviderKind::ModelOAuth => "model_oauth",
        CredentialProviderKind::ModelEndpoint => "model_endpoint",
    }
}

pub(crate) fn grant_exposure_to_str(value: CredentialGrantExposure) -> &'static str {
    match value {
        CredentialGrantExposure::Brokered => "brokered",
        CredentialGrantExposure::Retrievable => "retrievable",
    }
}

pub(crate) fn grant_exposure_from_str(
    value: &str,
) -> Result<CredentialGrantExposure, CredentialRegistryError> {
    match value {
        "brokered" => Ok(CredentialGrantExposure::Brokered),
        "retrievable" => Ok(CredentialGrantExposure::Retrievable),
        other => Err(CredentialRegistryError::Store {
            message: format!("unsupported credential grant exposure '{other}'"),
        }),
    }
}

pub(crate) fn provider_kind_from_str(
    value: &str,
) -> Result<CredentialProviderKind, CredentialRegistryError> {
    match value {
        "static_token" => Ok(CredentialProviderKind::StaticToken),
        "mcp_oauth" => Ok(CredentialProviderKind::McpOAuth),
        "github_app" => Ok(CredentialProviderKind::GitHubApp),
        "custom_oauth" => Ok(CredentialProviderKind::CustomOAuth),
        "model_api_key" => Ok(CredentialProviderKind::ModelApiKey),
        "model_oauth" => Ok(CredentialProviderKind::ModelOAuth),
        "model_endpoint" => Ok(CredentialProviderKind::ModelEndpoint),
        other => Err(CredentialRegistryError::Store {
            message: format!("unsupported credential provider kind '{other}'"),
        }),
    }
}

fn grant_status_to_str(value: CredentialGrantStatus) -> &'static str {
    match value {
        CredentialGrantStatus::Active => "active",
        CredentialGrantStatus::NeedsReauth => "needs_reauth",
        CredentialGrantStatus::Revoked => "revoked",
        CredentialGrantStatus::Failed => "failed",
    }
}

fn grant_status_from_str(value: &str) -> Result<CredentialGrantStatus, CredentialRegistryError> {
    match value {
        "active" => Ok(CredentialGrantStatus::Active),
        "needs_reauth" => Ok(CredentialGrantStatus::NeedsReauth),
        "revoked" => Ok(CredentialGrantStatus::Revoked),
        "failed" => Ok(CredentialGrantStatus::Failed),
        other => Err(CredentialRegistryError::Store {
            message: format!("unsupported credential grant status '{other}'"),
        }),
    }
}

pub(crate) fn credential_store_error(
    action: &str,
    error: crate::PgStoreError,
) -> CredentialRegistryError {
    CredentialRegistryError::Store {
        message: format!("{action}: {error}"),
    }
}

pub(crate) fn credential_sql_error(action: &str, error: sqlx::Error) -> CredentialRegistryError {
    CredentialRegistryError::Store {
        message: format!("{action}: {error}"),
    }
}

#[cfg(test)]
mod tests {
    use base64::Engine as _;

    use super::*;

    #[test]
    fn stored_provider_kinds_round_trip_and_pass_the_check() {
        for kind in [
            CredentialProviderKind::StaticToken,
            CredentialProviderKind::McpOAuth,
            CredentialProviderKind::GitHubApp,
            CredentialProviderKind::CustomOAuth,
            CredentialProviderKind::ModelApiKey,
            CredentialProviderKind::ModelOAuth,
            CredentialProviderKind::ModelEndpoint,
        ] {
            let stored = provider_kind_to_str(kind);
            assert_eq!(provider_kind_from_str(stored).unwrap(), kind);
            assert!(
                crate::CREDENTIALS_SCHEMA_SQL.contains(&format!("'{stored}'")),
                "{stored}"
            );
        }
        assert!(provider_kind_from_str("static_bearer").is_err());
    }

    #[test]
    fn persisted_aes_gcm_ciphertext_remains_readable_and_bound_to_its_aad() {
        let key = std::array::from_fn::<_, 32, _>(|i| i as u8);
        let cipher = Aes256Gcm::new_from_slice(&key).expect("32-byte key");
        let nonce = std::array::from_fn::<_, NONCE_LEN, _>(|i| i as u8);
        let aad = b"universe/secret/oauth_client_secret";
        // Independent AES-256-GCM fixture: ciphertext followed by the 16-byte tag,
        // produced with Node's crypto implementation and the key, nonce, and AAD above.
        let ciphertext = base64::engine::general_purpose::STANDARD
            .decode("N2ekaKyWtn7pbOTu0psdGW/9S3b73k/9ObzTEmBK3xs=")
            .expect("fixture base64");
        let secret = open_secret(&cipher, aad, &nonce, &ciphertext).expect("persisted secret");
        assert_eq!(secret.expose(), "persisted-secret");
        assert!(matches!(
            open_secret(
                &cipher,
                b"another/secret/oauth_client_secret",
                &nonce,
                &ciphertext
            ),
            Err(CredentialRegistryError::Store { .. })
        ));
        let mut tampered = ciphertext;
        tampered[0] ^= 1;
        assert!(matches!(
            open_secret(&cipher, aad, &nonce, &tampered),
            Err(CredentialRegistryError::Store { .. })
        ));
    }

    #[test]
    fn sealed_secrets_use_distinct_nonces_and_round_trip() {
        let cipher = Aes256Gcm::new_from_slice(&[7; 32]).expect("32-byte key");
        let secret = SecretValue::new("secret".to_owned());
        let aad = b"universe/secret/oauth_client_secret";
        let first = seal_secret(&cipher, aad, &secret).expect("first encryption");
        let second = seal_secret(&cipher, aad, &secret).expect("second encryption");
        assert_ne!(first.0, second.0);
        for (nonce, ciphertext) in [first, second] {
            assert_eq!(nonce.len(), NONCE_LEN);
            assert_eq!(
                open_secret(&cipher, aad, &nonce, &ciphertext)
                    .expect("decrypt")
                    .expose(),
                secret.expose()
            );
        }
    }
}
