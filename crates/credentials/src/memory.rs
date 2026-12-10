use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};

use async_trait::async_trait;

use crate::{
    CreateCredentialProviderRecord, CreateCredentialRecord, CreateOAuthClientRecord, CredentialId,
    CredentialProviderId, CredentialProviderRecord, CredentialProviderStore, CredentialRecord,
    CredentialRegistryError, CredentialStatus, CredentialStore, CredentialTokenRefresh,
    ListCredentials, OAuthClientId, OAuthClientRecord, OAuthClientStore, PutSecretRecord,
    ReplaceCredentialProviderRecord, SecretId, SecretRecordMeta, SecretStore, SecretValue,
    TokenCredentialUpdate,
};

#[derive(Clone, Default)]
pub struct InMemoryCredentialStore {
    inner: Arc<RwLock<BTreeMap<CredentialId, CredentialRecord>>>,
}

impl InMemoryCredentialStore {
    pub fn new() -> Self {
        Self::default()
    }
}

fn lock_poisoned() -> CredentialRegistryError {
    CredentialRegistryError::Store {
        message: "credential registry lock poisoned".to_owned(),
    }
}

#[async_trait]
impl CredentialStore for InMemoryCredentialStore {
    async fn create_credential(
        &self,
        record: CreateCredentialRecord,
    ) -> Result<CredentialRecord, CredentialRegistryError> {
        let record = record.into_record();
        record.validate()?;
        let mut inner = self.inner.write().map_err(|_| lock_poisoned())?;
        if inner.contains_key(&record.credential_id) {
            return Err(CredentialRegistryError::CredentialAlreadyExists {
                credential_id: record.credential_id,
            });
        }
        inner.insert(record.credential_id.clone(), record.clone());
        Ok(record)
    }

    async fn read_credential(
        &self,
        credential_id: &CredentialId,
    ) -> Result<CredentialRecord, CredentialRegistryError> {
        let inner = self.inner.read().map_err(|_| lock_poisoned())?;
        inner.get(credential_id).cloned().ok_or_else(|| {
            CredentialRegistryError::CredentialNotFound {
                credential_id: credential_id.clone(),
            }
        })
    }

    async fn list_credentials(
        &self,
        request: ListCredentials,
    ) -> Result<Vec<CredentialRecord>, CredentialRegistryError> {
        let inner = self.inner.read().map_err(|_| lock_poisoned())?;
        Ok(inner
            .values()
            .filter(|record| request.status.is_none_or(|status| record.status == status))
            .cloned()
            .collect())
    }

    async fn update_credential_status(
        &self,
        credential_id: &CredentialId,
        status: CredentialStatus,
        updated_at_ms: i64,
    ) -> Result<CredentialRecord, CredentialRegistryError> {
        let mut inner = self.inner.write().map_err(|_| lock_poisoned())?;
        let record = inner.get_mut(credential_id).ok_or_else(|| {
            CredentialRegistryError::CredentialNotFound {
                credential_id: credential_id.clone(),
            }
        })?;
        record.status = status;
        record.updated_at_ms = updated_at_ms;
        record.validate()?;
        Ok(record.clone())
    }

    async fn record_credential_refresh(
        &self,
        credential_id: &CredentialId,
        refresh: CredentialTokenRefresh,
    ) -> Result<CredentialRecord, CredentialRegistryError> {
        let mut inner = self.inner.write().map_err(|_| lock_poisoned())?;
        let record = inner.get_mut(credential_id).ok_or_else(|| {
            CredentialRegistryError::CredentialNotFound {
                credential_id: credential_id.clone(),
            }
        })?;
        record.access_token_secret = Some(refresh.access_token_secret);
        if let Some(refresh_token_secret) = refresh.refresh_token_secret {
            record.refresh_token_secret = Some(refresh_token_secret);
        }
        record.expires_at_ms = refresh.expires_at_ms;
        record.updated_at_ms = refresh.updated_at_ms;
        record.validate()?;
        Ok(record.clone())
    }

    async fn update_token_credential(
        &self,
        credential_id: &CredentialId,
        expected: Option<&SecretId>,
        update: TokenCredentialUpdate,
    ) -> Result<Option<CredentialRecord>, CredentialRegistryError> {
        let mut inner = self.inner.write().map_err(|_| lock_poisoned())?;
        let record = inner.get_mut(credential_id).ok_or_else(|| {
            CredentialRegistryError::CredentialNotFound {
                credential_id: credential_id.clone(),
            }
        })?;
        if record.access_token_secret.as_ref() != expected {
            return Ok(None);
        }
        let next = update.apply(record);
        next.validate()?;
        *record = next.clone();
        Ok(Some(next))
    }

    async fn record_credential_lease(
        &self,
        credential_id: &CredentialId,
        leased_at_ms: i64,
    ) -> Result<CredentialRecord, CredentialRegistryError> {
        let mut inner = self.inner.write().map_err(|_| lock_poisoned())?;
        let record = inner.get_mut(credential_id).ok_or_else(|| {
            CredentialRegistryError::CredentialNotFound {
                credential_id: credential_id.clone(),
            }
        })?;
        record.last_leased_at_ms = Some(leased_at_ms);
        record.lease_count = record.lease_count.saturating_add(1);
        record.validate()?;
        Ok(record.clone())
    }

    async fn record_credential_mint_expiry(
        &self,
        credential_id: &CredentialId,
        expires_at_ms: i64,
        updated_at_ms: i64,
    ) -> Result<CredentialRecord, CredentialRegistryError> {
        let mut inner = self.inner.write().map_err(|_| lock_poisoned())?;
        let record = inner.get_mut(credential_id).ok_or_else(|| {
            CredentialRegistryError::CredentialNotFound {
                credential_id: credential_id.clone(),
            }
        })?;
        record.expires_at_ms = Some(expires_at_ms);
        record.updated_at_ms = updated_at_ms;
        record.validate()?;
        Ok(record.clone())
    }

    async fn delete_credential(
        &self,
        credential_id: &CredentialId,
    ) -> Result<CredentialRecord, CredentialRegistryError> {
        let mut inner = self.inner.write().map_err(|_| lock_poisoned())?;
        inner
            .remove(credential_id)
            .ok_or_else(|| CredentialRegistryError::CredentialNotFound {
                credential_id: credential_id.clone(),
            })
    }
}

#[derive(Clone, Default)]
pub struct InMemoryOAuthClientStore {
    inner: Arc<RwLock<BTreeMap<OAuthClientId, OAuthClientRecord>>>,
}

impl InMemoryOAuthClientStore {
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl OAuthClientStore for InMemoryOAuthClientStore {
    async fn create_oauth_client(
        &self,
        record: CreateOAuthClientRecord,
    ) -> Result<OAuthClientRecord, CredentialRegistryError> {
        let record = record.into_record();
        record.validate()?;
        let mut inner = self.inner.write().map_err(|_| lock_poisoned())?;
        if inner.contains_key(&record.client_id) {
            return Err(CredentialRegistryError::ClientAlreadyExists {
                client_id: record.client_id,
            });
        }
        inner.insert(record.client_id.clone(), record.clone());
        Ok(record)
    }

    async fn read_oauth_client(
        &self,
        client_id: &OAuthClientId,
    ) -> Result<OAuthClientRecord, CredentialRegistryError> {
        let inner = self.inner.read().map_err(|_| lock_poisoned())?;
        inner
            .get(client_id)
            .cloned()
            .ok_or_else(|| CredentialRegistryError::ClientNotFound {
                client_id: client_id.clone(),
            })
    }

    async fn list_oauth_clients(&self) -> Result<Vec<OAuthClientRecord>, CredentialRegistryError> {
        let inner = self.inner.read().map_err(|_| lock_poisoned())?;
        Ok(inner.values().cloned().collect())
    }

    async fn delete_oauth_client(
        &self,
        client_id: &OAuthClientId,
    ) -> Result<OAuthClientRecord, CredentialRegistryError> {
        let mut inner = self.inner.write().map_err(|_| lock_poisoned())?;
        inner
            .remove(client_id)
            .ok_or_else(|| CredentialRegistryError::ClientNotFound {
                client_id: client_id.clone(),
            })
    }
}

#[derive(Clone, Default)]
pub struct InMemoryCredentialProviderStore {
    inner: Arc<RwLock<BTreeMap<CredentialProviderId, CredentialProviderRecord>>>,
}

impl InMemoryCredentialProviderStore {
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl CredentialProviderStore for InMemoryCredentialProviderStore {
    async fn create_credential_provider(
        &self,
        record: CreateCredentialProviderRecord,
    ) -> Result<CredentialProviderRecord, CredentialRegistryError> {
        let record = record.into_record();
        record.validate()?;
        let mut inner = self.inner.write().map_err(|_| lock_poisoned())?;
        if inner.contains_key(&record.provider_id) {
            return Err(CredentialRegistryError::ProviderAlreadyExists {
                provider_id: record.provider_id,
            });
        }
        inner.insert(record.provider_id.clone(), record.clone());
        Ok(record)
    }

    async fn read_credential_provider(
        &self,
        provider_id: &CredentialProviderId,
    ) -> Result<CredentialProviderRecord, CredentialRegistryError> {
        let inner = self.inner.read().map_err(|_| lock_poisoned())?;
        inner
            .get(provider_id)
            .cloned()
            .ok_or_else(|| CredentialRegistryError::ProviderNotFound {
                provider_id: provider_id.clone(),
            })
    }

    async fn list_credential_providers(
        &self,
    ) -> Result<Vec<CredentialProviderRecord>, CredentialRegistryError> {
        let inner = self.inner.read().map_err(|_| lock_poisoned())?;
        Ok(inner.values().cloned().collect())
    }

    async fn delete_credential_provider(
        &self,
        provider_id: &CredentialProviderId,
    ) -> Result<CredentialProviderRecord, CredentialRegistryError> {
        let mut inner = self.inner.write().map_err(|_| lock_poisoned())?;
        inner
            .remove(provider_id)
            .ok_or_else(|| CredentialRegistryError::ProviderNotFound {
                provider_id: provider_id.clone(),
            })
    }

    async fn replace_credential_provider(
        &self,
        record: ReplaceCredentialProviderRecord,
        expected_credential: Option<&SecretId>,
    ) -> Result<Option<CredentialProviderRecord>, CredentialRegistryError> {
        let mut inner = self.inner.write().map_err(|_| lock_poisoned())?;
        let current = inner.get_mut(&record.provider_id).ok_or_else(|| {
            CredentialRegistryError::ProviderNotFound {
                provider_id: record.provider_id.clone(),
            }
        })?;
        if current.credential_secret.as_ref() != expected_credential {
            return Ok(None);
        }
        let next = record.into_record(current);
        next.validate()?;
        *current = next.clone();
        Ok(Some(next))
    }
}

/// In-memory secret store for tests. Values are held in plaintext in memory;
/// this adapter must never back a production deployment.
#[derive(Clone, Default)]
pub struct InMemorySecretStore {
    inner: Arc<RwLock<BTreeMap<SecretId, (SecretRecordMeta, SecretValue)>>>,
}

impl InMemorySecretStore {
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl SecretStore for InMemorySecretStore {
    async fn put_secret(
        &self,
        record: PutSecretRecord,
    ) -> Result<SecretRecordMeta, CredentialRegistryError> {
        record.validate()?;
        let mut inner = self.inner.write().map_err(|_| lock_poisoned())?;
        if inner.contains_key(&record.secret_id) {
            return Err(CredentialRegistryError::SecretAlreadyExists {
                secret_id: record.secret_id,
            });
        }
        let meta = SecretRecordMeta {
            secret_id: record.secret_id.clone(),
            secret_kind: record.secret_kind,
            created_at_ms: record.created_at_ms,
            updated_at_ms: record.created_at_ms,
        };
        inner.insert(record.secret_id, (meta.clone(), record.value));
        Ok(meta)
    }

    async fn read_secret(
        &self,
        secret_id: &SecretId,
    ) -> Result<(SecretRecordMeta, SecretValue), CredentialRegistryError> {
        let inner = self.inner.read().map_err(|_| lock_poisoned())?;
        inner
            .get(secret_id)
            .cloned()
            .ok_or_else(|| CredentialRegistryError::SecretNotFound {
                secret_id: secret_id.clone(),
            })
    }

    async fn delete_secret(&self, secret_id: &SecretId) -> Result<(), CredentialRegistryError> {
        let mut inner = self.inner.write().map_err(|_| lock_poisoned())?;
        inner
            .remove(secret_id)
            .map(|_| ())
            .ok_or_else(|| CredentialRegistryError::SecretNotFound {
                secret_id: secret_id.clone(),
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CredentialProviderKind, SECRET_KIND_STATIC_TOKEN};

    fn credential_request(credential_id: &str) -> CreateCredentialRecord {
        CreateCredentialRecord {
            credential_id: CredentialId::new(credential_id),
            provider_id: "static".to_owned(),
            provider_kind: CredentialProviderKind::StaticToken,
            exposure: crate::CredentialExposure::Brokered,
            created_by: api::Attribution::Local,
            display_name: None,
            subject_hint: None,
            scopes: Vec::new(),
            audience: None,
            access_token_secret: Some(SecretId::new("authsec_1")),
            refresh_token_secret: None,
            oauth_client: None,
            expires_at_ms: None,
            status: CredentialStatus::Active,
            metadata: serde_json::Value::Object(Default::default()),
            created_at_ms: 10,
        }
    }

    #[tokio::test]
    async fn in_memory_credential_store_supports_crud_and_status_updates() {
        let store = InMemoryCredentialStore::new();

        let created = store
            .create_credential(credential_request("cred_1"))
            .await
            .expect("create credential");
        assert_eq!(created.updated_at_ms, created.created_at_ms);

        assert!(matches!(
            store.create_credential(credential_request("cred_1")).await,
            Err(CredentialRegistryError::CredentialAlreadyExists { .. })
        ));

        let listed = store
            .list_credentials(ListCredentials::default())
            .await
            .expect("list credentials");
        assert_eq!(listed, vec![created.clone()]);

        let first_lease = store
            .record_credential_lease(&created.credential_id, 15)
            .await
            .expect("record first lease");
        assert_eq!(first_lease.last_leased_at_ms, Some(15));
        assert_eq!(first_lease.lease_count, 1);
        let second_lease = store
            .record_credential_lease(&created.credential_id, 16)
            .await
            .expect("record second lease");
        assert_eq!(second_lease.last_leased_at_ms, Some(16));
        assert_eq!(second_lease.lease_count, 2);

        let revoked = store
            .update_credential_status(&created.credential_id, CredentialStatus::Revoked, 20)
            .await
            .expect("revoke credential");
        assert_eq!(revoked.status, CredentialStatus::Revoked);
        assert_eq!(revoked.updated_at_ms, 20);

        let active = store
            .list_credentials(ListCredentials {
                status: Some(CredentialStatus::Active),
            })
            .await
            .expect("list active credentials");
        assert!(active.is_empty());

        store
            .delete_credential(&created.credential_id)
            .await
            .expect("delete credential");
        assert!(matches!(
            store.read_credential(&created.credential_id).await,
            Err(CredentialRegistryError::CredentialNotFound { .. })
        ));
    }

    #[tokio::test]
    async fn in_memory_token_credential_update_writes_only_over_the_expected_value() {
        let store = InMemoryCredentialStore::new();
        let credential_id = CredentialId::new("cred_1");
        store
            .create_credential(credential_request("cred_1"))
            .await
            .expect("create credential");
        let replacement = |secret: &str| TokenCredentialUpdate {
            access_token_secret: Some(SecretId::new(secret)),
            display_name: Some("Renamed".into()),
            subject_hint: None,
            scopes: vec!["read".into()],
            audience: Some("https://api.example.com".into()),
            metadata: serde_json::json!({"owner": "ops"}),
            expires_at_ms: Some(50),
            updated_at_ms: 20,
        };

        let swapped = store
            .update_token_credential(
                &credential_id,
                Some(&SecretId::new("authsec_1")),
                replacement("authsec_2"),
            )
            .await
            .expect("update")
            .expect("expected value matched");
        assert_eq!(
            swapped.access_token_secret,
            Some(SecretId::new("authsec_2"))
        );
        assert_eq!(swapped.expires_at_ms, Some(50));
        assert_eq!(swapped.display_name.as_deref(), Some("Renamed"));
        assert_eq!(swapped.scopes, ["read"]);
        assert_eq!(swapped.metadata, serde_json::json!({"owner": "ops"}));

        // Settings alone change under the value the credential already holds.
        let mut settings_only = replacement("authsec_2");
        settings_only.display_name = None;
        let kept = store
            .update_token_credential(
                &credential_id,
                Some(&SecretId::new("authsec_2")),
                settings_only,
            )
            .await
            .expect("update")
            .expect("expected value matched");
        assert_eq!(kept.access_token_secret, Some(SecretId::new("authsec_2")));
        assert_eq!(kept.display_name, None);

        // A writer that read the old value loses and changes nothing, and so
        // does one that saw no value at all.
        for stale_expected in [Some(SecretId::new("authsec_1")), None] {
            let stale = store
                .update_token_credential(
                    &credential_id,
                    stale_expected.as_ref(),
                    replacement("authsec_3"),
                )
                .await
                .expect("update");
            assert!(stale.is_none(), "{stale_expected:?}");
        }
        assert_eq!(
            store
                .read_credential(&credential_id)
                .await
                .expect("read")
                .access_token_secret,
            Some(SecretId::new("authsec_2"))
        );

        assert!(matches!(
            store
                .update_token_credential(
                    &CredentialId::new("cred_missing"),
                    Some(&SecretId::new("authsec_1")),
                    replacement("authsec_4"),
                )
                .await,
            Err(CredentialRegistryError::CredentialNotFound { .. })
        ));
    }

    #[tokio::test]
    async fn in_memory_token_credential_without_a_value_updates_only_while_it_has_none() {
        let store = InMemoryCredentialStore::new();
        let credential_id = CredentialId::new("cred_unset");
        let mut request = credential_request("cred_unset");
        request.access_token_secret = None;
        store
            .create_credential(request)
            .await
            .expect("create credential");
        let update = |secret: Option<&str>| TokenCredentialUpdate {
            access_token_secret: secret.map(SecretId::new),
            display_name: Some("Tracker".into()),
            subject_hint: None,
            scopes: Vec::new(),
            audience: None,
            metadata: serde_json::json!({}),
            expires_at_ms: None,
            updated_at_ms: 20,
        };

        // Settings change while it still has no value, and it keeps none.
        let renamed = store
            .update_token_credential(&credential_id, None, update(None))
            .await
            .expect("update")
            .expect("still without a value");
        assert_eq!(renamed.access_token_secret, None);
        assert_eq!(renamed.display_name.as_deref(), Some("Tracker"));

        // A writer that expected some value loses.
        assert!(
            store
                .update_token_credential(
                    &credential_id,
                    Some(&SecretId::new("authsec_1")),
                    update(Some("authsec_2")),
                )
                .await
                .expect("update")
                .is_none()
        );

        // The first value is set over none; a second writer that also saw
        // none then loses.
        let set = store
            .update_token_credential(&credential_id, None, update(Some("authsec_2")))
            .await
            .expect("update")
            .expect("still without a value");
        assert_eq!(set.access_token_secret, Some(SecretId::new("authsec_2")));
        assert!(
            store
                .update_token_credential(&credential_id, None, update(Some("authsec_3")))
                .await
                .expect("update")
                .is_none()
        );
    }

    #[tokio::test]
    async fn in_memory_provider_replacement_swaps_only_from_the_expected_credential() {
        use crate::{
            CredentialProviderConfig, CredentialProviderId, CredentialProviderStatus,
            ModelApiKeyConfig,
        };

        let store = InMemoryCredentialProviderStore::new();
        let provider = |secret: &str, at: i64| CreateCredentialProviderRecord {
            provider_id: CredentialProviderId::new("model:openai"),
            display_name: None,
            config: CredentialProviderConfig::ModelApiKey(ModelApiKeyConfig::default()),
            credential_secret: Some(SecretId::new(secret)),
            status: CredentialProviderStatus::Active,
            bindable: None,
            created_at_ms: at,
        };
        store
            .create_credential_provider(provider("authsec_1", 10))
            .await
            .expect("create provider");

        let replaced = store
            .replace_credential_provider(
                provider("authsec_2", 20).into_replacement(),
                Some(&SecretId::new("authsec_1")),
            )
            .await
            .expect("replace")
            .expect("expected credential matched");
        assert_eq!(replaced.credential_secret, Some(SecretId::new("authsec_2")));
        assert_eq!(replaced.created_at_ms, 10, "creation time is kept");

        // A writer that read the old credential loses and changes nothing.
        assert!(
            store
                .replace_credential_provider(
                    provider("authsec_3", 30).into_replacement(),
                    Some(&SecretId::new("authsec_1")),
                )
                .await
                .expect("replace")
                .is_none()
        );
        assert_eq!(
            store
                .read_credential_provider(&CredentialProviderId::new("model:openai"))
                .await
                .expect("read")
                .credential_secret,
            Some(SecretId::new("authsec_2"))
        );
    }

    #[tokio::test]
    async fn in_memory_secret_store_round_trips_values() {
        let store = InMemorySecretStore::new();

        let meta = store
            .put_secret(PutSecretRecord {
                secret_id: SecretId::new("authsec_1"),
                secret_kind: SECRET_KIND_STATIC_TOKEN.to_owned(),
                value: SecretValue::new("token-123"),
                created_at_ms: 10,
            })
            .await
            .expect("put secret");
        assert_eq!(meta.secret_kind, SECRET_KIND_STATIC_TOKEN);

        assert!(matches!(
            store
                .put_secret(PutSecretRecord {
                    secret_id: SecretId::new("authsec_1"),
                    secret_kind: SECRET_KIND_STATIC_TOKEN.to_owned(),
                    value: SecretValue::new("token-456"),
                    created_at_ms: 11,
                })
                .await,
            Err(CredentialRegistryError::SecretAlreadyExists { .. })
        ));

        let (read_meta, value) = store
            .read_secret(&SecretId::new("authsec_1"))
            .await
            .expect("read secret");
        assert_eq!(read_meta, meta);
        assert_eq!(value.expose(), "token-123");

        store
            .delete_secret(&SecretId::new("authsec_1"))
            .await
            .expect("delete secret");
        assert!(matches!(
            store.read_secret(&SecretId::new("authsec_1")).await,
            Err(CredentialRegistryError::SecretNotFound { .. })
        ));
    }
}
