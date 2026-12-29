//! Credential vaults as the runtime uses them.
//!
//! A vault holds credentials (with the renewal settings of OAuth token sets),
//! model providers and the sealed values behind them. Every universe has its own vault, with the
//! universe's id, and may have shared vaults attached after it in an ordered
//! list. A reference stored in a universe (an MCP server's credential, a
//! header, a variable of an environment) names the vault it points into, so it is
//! resolved through that vault alone. A model provider is looked up by id
//! through the list, own vault first, at every use.
//!
//! [`CredentialVaults`] is the one place that turns a vault id into the stores
//! and the token broker that serve it. Each vault gets its own broker: the
//! GitHub App token cache and refresh single-flight are keyed by credential id,
//! and credential ids are unique only inside one vault.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex as StdMutex},
};

use async_trait::async_trait;
use credentials::{
    CredentialId, CredentialProviderId, CredentialProviderKind, CredentialProviderStore,
    CredentialRefreshLock, CredentialStore, CredentialTokenBroker, GitHubApiClient,
    GitHubAppRuntime, HttpGitHubApiClient, HttpOAuthTokenClient, OAuthClientStore,
    OAuthRefreshRuntime, OAuthTokenClient, RegistryTokenBroker, SecretStore,
    model_auth_provider_id,
};
use llm_runtime::provider_keys::{ModelProviderResolver, ProviderKeyError, ResolvedModelProvider};
use store_pg::{PgStore, PgStoreError};
use thiserror::Error;
use uuid::Uuid;

use crate::worker::StoredModelProviderResolver;

/// The stores one vault's credentials are served from, all bound to it.
pub struct VaultStores {
    pub credentials: Arc<dyn CredentialStore>,
    pub providers: Arc<dyn CredentialProviderStore>,
    pub secrets: Arc<dyn SecretStore>,
    pub clients: Arc<dyn OAuthClientStore>,
    pub locks: Arc<dyn CredentialRefreshLock>,
}

/// The credential stores and token broker of one vault.
pub struct VaultCredentials {
    vault_id: Uuid,
    credentials: Arc<dyn CredentialStore>,
    providers: Arc<dyn CredentialProviderStore>,
    secrets: Arc<dyn SecretStore>,
    broker: Arc<dyn CredentialTokenBroker>,
    model_providers: StoredModelProviderResolver,
}

impl VaultCredentials {
    pub fn new(
        vault_id: Uuid,
        credentials: Arc<dyn CredentialStore>,
        providers: Arc<dyn CredentialProviderStore>,
        secrets: Arc<dyn SecretStore>,
        broker: Arc<dyn CredentialTokenBroker>,
    ) -> Self {
        let model_providers =
            StoredModelProviderResolver::new(providers.clone(), secrets.clone(), broker.clone());
        Self {
            vault_id,
            credentials,
            providers,
            secrets,
            broker,
            model_providers,
        }
    }

    /// A vault served by a store bound to it, with a broker that refreshes
    /// OAuth credentials through `token_client` and mints GitHub App installation
    /// tokens through `github`.
    pub fn from_store(
        store: Arc<PgStore>,
        token_client: Arc<dyn OAuthTokenClient>,
        github: Arc<dyn GitHubApiClient>,
    ) -> Self {
        Self::from_stores(
            store.config().vault_id,
            VaultStores {
                credentials: store.clone(),
                providers: store.clone(),
                secrets: store.clone(),
                clients: store.clone(),
                locks: store.clone(),
            },
            token_client,
            github,
        )
    }

    /// A vault served by `stores`, all of them bound to `vault_id`, with a
    /// broker over those stores alone: OAuth credentials refresh through the
    /// vault's clients and GitHub App installation tokens are minted with the
    /// vault's own App providers and keys.
    pub fn from_stores(
        vault_id: Uuid,
        stores: VaultStores,
        token_client: Arc<dyn OAuthTokenClient>,
        github: Arc<dyn GitHubApiClient>,
    ) -> Self {
        let VaultStores {
            credentials,
            providers,
            secrets,
            clients,
            locks,
        } = stores;
        let broker = RegistryTokenBroker::new(credentials.clone(), secrets.clone(), locks)
            .with_oauth_refresh(OAuthRefreshRuntime::new(clients, token_client))
            .with_token_source(
                CredentialProviderKind::GitHubApp,
                Arc::new(GitHubAppRuntime::new(
                    providers.clone(),
                    github,
                    credentials.clone(),
                    secrets.clone(),
                )),
            );
        Self::new(vault_id, credentials, providers, secrets, Arc::new(broker))
    }

    pub fn vault_id(&self) -> Uuid {
        self.vault_id
    }

    pub fn credentials(&self) -> &Arc<dyn CredentialStore> {
        &self.credentials
    }

    pub fn providers(&self) -> &Arc<dyn CredentialProviderStore> {
        &self.providers
    }

    pub fn secrets(&self) -> &Arc<dyn SecretStore> {
        &self.secrets
    }

    /// The vault's token broker. Never use it for a credential of another vault.
    pub fn broker(&self) -> &Arc<dyn CredentialTokenBroker> {
        &self.broker
    }

    /// The model providers of this vault alone.
    pub fn model_providers(&self) -> &StoredModelProviderResolver {
        &self.model_providers
    }
}

#[derive(Debug, Error)]
pub enum VaultLookupError {
    #[error("credential vault {vault} does not exist")]
    VaultNotFound { vault: String },

    #[error("credential vault lookup failed: {message}")]
    Store { message: String },
}

impl From<PgStoreError> for VaultLookupError {
    fn from(error: PgStoreError) -> Self {
        match error {
            PgStoreError::VaultNotFound { vault } => Self::VaultNotFound { vault },
            other => Self::Store {
                message: other.to_string(),
            },
        }
    }
}

/// The vaults a runtime can reach, and each universe's list of them.
#[async_trait]
pub trait VaultDirectory: Send + Sync {
    /// The stores and broker of one vault. Cheap: built once per vault and
    /// reused.
    fn vault(&self, vault_id: Uuid) -> Arc<VaultCredentials>;

    /// The universe's vaults in lookup order, its own first.
    async fn universe_vaults(&self, universe_id: Uuid) -> Result<Vec<Uuid>, VaultLookupError>;

    /// The first vault of the universe's list that holds the provider.
    async fn provider_vault(
        &self,
        universe_id: Uuid,
        provider_id: &CredentialProviderId,
    ) -> Result<Option<Uuid>, VaultLookupError>;

    /// The first vault of the universe's list that holds the credential.
    async fn credential_vault(
        &self,
        universe_id: Uuid,
        credential_id: &CredentialId,
    ) -> Result<Option<Uuid>, VaultLookupError>;

    /// Whether the vault is in the universe's list, its own included.
    async fn vault_attached(
        &self,
        universe_id: Uuid,
        vault_id: Uuid,
    ) -> Result<bool, VaultLookupError>;

    /// The shared vault a reference names by UUID or handle.
    async fn resolve_shared_vault(&self, reference: &str) -> Result<Uuid, VaultLookupError>;
}

/// The Postgres vaults of a deployment, with one cached bundle per vault.
pub struct CredentialVaults {
    base: PgStore,
    token_client: Arc<dyn OAuthTokenClient>,
    github: Arc<dyn GitHubApiClient>,
    entries: StdMutex<HashMap<Uuid, CachedVault>>,
}

#[derive(Clone)]
struct CachedVault {
    store: Arc<PgStore>,
    credentials: Arc<VaultCredentials>,
}

impl CredentialVaults {
    /// Vaults on `store`'s pool and secrets master key, reaching OAuth token
    /// endpoints and GitHub through the given clients.
    pub fn new(
        store: &PgStore,
        token_client: Arc<dyn OAuthTokenClient>,
        github: Arc<dyn GitHubApiClient>,
    ) -> Self {
        Self {
            base: store.for_vault(Uuid::nil()),
            token_client,
            github,
            entries: StdMutex::new(HashMap::new()),
        }
    }

    /// The vaults of a deployment, reaching OAuth token endpoints and GitHub
    /// through the deployment's shared clients.
    pub fn from_deployment(
        stores: &crate::config::DeploymentStores,
        clients: &crate::universe::DeploymentClients,
    ) -> Self {
        Self::new(
            &stores.store_for(Uuid::nil()),
            clients.oauth_token.clone(),
            clients.github.clone(),
        )
    }

    /// Vaults on `store`'s pool with HTTP clients of their own, for a process
    /// that serves one universe from a bare store. OAuth refreshes reach
    /// exactly what MCP discovery and tool calls may reach: public HTTPS plus
    /// the deployment's listed private destinations.
    pub fn with_default_clients(store: &PgStore) -> anyhow::Result<Self> {
        let oauth_http: Arc<dyn credentials::OAuthMetadataClient> = Arc::new(
            crate::worker::mcp::McpPrivateNetworkPolicy::from_env()
                .map_err(anyhow::Error::msg)?
                .oauth_http_client(),
        );
        let token_client: Arc<dyn OAuthTokenClient> = Arc::new(
            HttpOAuthTokenClient::new_with_mcp_http(oauth_http)
                .map_err(|error| anyhow::anyhow!("construct oauth token client: {error}"))?,
        );
        let github: Arc<dyn GitHubApiClient> = Arc::new(
            HttpGitHubApiClient::new()
                .map_err(|error| anyhow::anyhow!("construct github api client: {error}"))?,
        );
        Ok(Self::new(store, token_client, github))
    }

    pub fn pool(&self) -> &sqlx::PgPool {
        self.base.pool()
    }

    /// A store serving the vault's credential traits, and nothing else.
    pub fn store(&self, vault_id: Uuid) -> Arc<PgStore> {
        self.cached(vault_id).store
    }

    /// Forget a vault's bundle, for a universe that is gone. A later use
    /// builds a new one.
    pub fn evict(&self, vault_id: Uuid) {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&vault_id);
    }

    fn cached(&self, vault_id: Uuid) -> CachedVault {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        entries
            .entry(vault_id)
            .or_insert_with(|| {
                let store = Arc::new(self.base.for_vault(vault_id));
                let credentials = Arc::new(VaultCredentials::from_store(
                    store.clone(),
                    self.token_client.clone(),
                    self.github.clone(),
                ));
                CachedVault { store, credentials }
            })
            .clone()
    }
}

#[async_trait]
impl VaultDirectory for CredentialVaults {
    fn vault(&self, vault_id: Uuid) -> Arc<VaultCredentials> {
        self.cached(vault_id).credentials
    }

    async fn universe_vaults(&self, universe_id: Uuid) -> Result<Vec<Uuid>, VaultLookupError> {
        Ok(store_pg::read_universe_vaults(self.pool(), universe_id)
            .await?
            .into_iter()
            .map(|entry| entry.vault_id)
            .collect())
    }

    async fn provider_vault(
        &self,
        universe_id: Uuid,
        provider_id: &CredentialProviderId,
    ) -> Result<Option<Uuid>, VaultLookupError> {
        Ok(store_pg::find_provider_vault(self.pool(), universe_id, provider_id.as_str()).await?)
    }

    async fn credential_vault(
        &self,
        universe_id: Uuid,
        credential_id: &CredentialId,
    ) -> Result<Option<Uuid>, VaultLookupError> {
        Ok(
            store_pg::find_credential_vault(self.pool(), universe_id, credential_id.as_str())
                .await?,
        )
    }

    async fn vault_attached(
        &self,
        universe_id: Uuid,
        vault_id: Uuid,
    ) -> Result<bool, VaultLookupError> {
        Ok(store_pg::vault_attached(self.pool(), universe_id, vault_id).await?)
    }

    async fn resolve_shared_vault(&self, reference: &str) -> Result<Uuid, VaultLookupError> {
        Ok(store_pg::resolve_shared_vault(self.pool(), reference).await?)
    }
}

/// A universe's model providers: each id resolves in the first vault of the
/// universe's list that holds it, looked up again at every use so a provider
/// added, removed or attached takes effect from the next request.
#[derive(Clone)]
pub struct UniverseModelProviders {
    universe_id: Uuid,
    vaults: Arc<dyn VaultDirectory>,
}

impl UniverseModelProviders {
    pub fn new(universe_id: Uuid, vaults: Arc<dyn VaultDirectory>) -> Self {
        Self {
            universe_id,
            vaults,
        }
    }

    /// The vault that serves the provider, if any holds it.
    pub async fn provider_vault(
        &self,
        provider_id: &str,
    ) -> Result<Option<Uuid>, ProviderKeyError> {
        let row_id = CredentialProviderId::try_new(model_auth_provider_id(provider_id)).map_err(
            |error| ProviderKeyError::Backend {
                provider_id: provider_id.to_owned(),
                message: format!("invalid model credential provider id: {error}"),
            },
        )?;
        self.vaults
            .provider_vault(self.universe_id, &row_id)
            .await
            .map_err(|error| ProviderKeyError::Backend {
                provider_id: provider_id.to_owned(),
                message: error.to_string(),
            })
    }

    /// The provider as the vault that serves it resolves it, with that
    /// vault. `None` when no vault of the universe holds it. A record that
    /// cannot be used stops the lookup: a later vault never stands in for it.
    pub async fn resolve_with_vault(
        &self,
        provider_id: &str,
    ) -> Result<Option<(Uuid, ResolvedModelProvider)>, ProviderKeyError> {
        let Some(vault_id) = self.provider_vault(provider_id).await? else {
            return Ok(None);
        };
        match self
            .vaults
            .vault(vault_id)
            .model_providers()
            .resolve_model_provider(provider_id)
            .await?
        {
            Some(provider) => Ok(Some((vault_id, provider))),
            // Removed between the lookup and the read: fail this request
            // rather than fall through to another vault.
            None => Err(ProviderKeyError::NotUsable {
                provider_id: provider_id.to_owned(),
                message: "the model provider was removed while it was being resolved".to_owned(),
            }),
        }
    }
}

#[async_trait]
impl ModelProviderResolver for UniverseModelProviders {
    async fn resolve_model_provider(
        &self,
        provider_id: &str,
    ) -> Result<Option<ResolvedModelProvider>, ProviderKeyError> {
        Ok(self
            .resolve_with_vault(provider_id)
            .await?
            .map(|(_, provider)| provider))
    }
}

/// What a new reference in a universe names.
#[derive(Clone, Copy, Debug)]
pub(crate) enum CredentialReference<'a> {
    Credential(&'a CredentialId),
    Provider(&'a CredentialProviderId),
}

#[derive(Debug, Error, PartialEq, Eq)]
pub(crate) enum ReferenceVaultError {
    #[error("credential vault {vault} is not attached to this universe")]
    NotAttached { vault: String },

    #[error("credential vault lookup failed: {message}")]
    Lookup { message: String },
}

/// The vault a reference written now points into. A vault the writer names
/// (by shared vault UUID or handle, or the universe's id for its own vault)
/// must be in the universe's list. Without one, the first vault of the list
/// that holds the credential; when none does, the universe's own vault, whose
/// read then reports the credential missing.
pub(crate) async fn resolve_reference_vault(
    vaults: &dyn VaultDirectory,
    universe_id: Uuid,
    vault: Option<&str>,
    reference: CredentialReference<'_>,
) -> Result<Uuid, ReferenceVaultError> {
    let lookup = |error: VaultLookupError| ReferenceVaultError::Lookup {
        message: error.to_string(),
    };
    let Some(vault) = vault else {
        let found = match reference {
            CredentialReference::Credential(credential_id) => {
                vaults.credential_vault(universe_id, credential_id).await
            }
            CredentialReference::Provider(provider_id) => {
                vaults.provider_vault(universe_id, provider_id).await
            }
        }
        .map_err(lookup)?;
        return Ok(found.unwrap_or(universe_id));
    };
    if Uuid::parse_str(vault).is_ok_and(|id| id == universe_id) {
        return Ok(universe_id);
    }
    let not_attached = || ReferenceVaultError::NotAttached {
        vault: vault.to_owned(),
    };
    let vault_id = match vaults.resolve_shared_vault(vault).await {
        Ok(vault_id) => vault_id,
        Err(VaultLookupError::VaultNotFound { .. }) => return Err(not_attached()),
        Err(error) => return Err(lookup(error)),
    };
    if vaults
        .vault_attached(universe_id, vault_id)
        .await
        .map_err(lookup)?
    {
        Ok(vault_id)
    } else {
        Err(not_attached())
    }
}

#[cfg(test)]
pub(crate) mod testing {
    //! In-memory vaults for unit tests: one in-memory store set per vault.

    use std::collections::BTreeMap;

    use credentials::{
        CreateCredentialProviderRecord, CreateCredentialRecord, CredentialExposure,
        CredentialProviderConfig, CredentialProviderStatus, CredentialRegistryError,
        CredentialStatus, InMemoryCredentialLocks, InMemoryCredentialProviderStore,
        InMemoryCredentialStore, InMemorySecretStore, ModelApiKeyConfig, PutSecretRecord,
        SECRET_KIND_MODEL_API_KEY, SECRET_KIND_STATIC_TOKEN, SecretId, SecretValue,
    };

    use super::*;

    /// The stores of one in-memory vault.
    #[derive(Clone)]
    pub(crate) struct MemoryVault {
        pub(crate) credentials: Arc<InMemoryCredentialStore>,
        pub(crate) providers: Arc<InMemoryCredentialProviderStore>,
        pub(crate) secrets: Arc<InMemorySecretStore>,
        pub(crate) bundle: Arc<VaultCredentials>,
    }

    impl MemoryVault {
        fn new(vault_id: Uuid) -> Self {
            Self::with_broker(vault_id, None)
        }

        fn with_broker(vault_id: Uuid, broker: Option<Arc<dyn CredentialTokenBroker>>) -> Self {
            let credentials = Arc::new(InMemoryCredentialStore::new());
            let providers = Arc::new(InMemoryCredentialProviderStore::new());
            let secrets = Arc::new(InMemorySecretStore::new());
            let broker = broker.unwrap_or_else(|| {
                Arc::new(RegistryTokenBroker::new(
                    credentials.clone(),
                    secrets.clone(),
                    Arc::new(InMemoryCredentialLocks::new()),
                ))
            });
            let bundle = Arc::new(VaultCredentials::new(
                vault_id,
                credentials.clone(),
                providers.clone(),
                secrets.clone(),
                broker,
            ));
            Self {
                credentials,
                providers,
                secrets,
                bundle,
            }
        }
    }

    /// Vaults and universe lists held in memory.
    #[derive(Default)]
    pub(crate) struct MemoryVaults {
        vaults: StdMutex<HashMap<Uuid, MemoryVault>>,
        handles: StdMutex<BTreeMap<String, Uuid>>,
        lists: StdMutex<HashMap<Uuid, Vec<Uuid>>>,
    }

    impl MemoryVaults {
        pub(crate) fn new() -> Self {
            Self::default()
        }

        /// The vault's stores, created empty on first use.
        pub(crate) fn memory(&self, vault_id: Uuid) -> MemoryVault {
            self.vaults
                .lock()
                .unwrap()
                .entry(vault_id)
                .or_insert_with(|| MemoryVault::new(vault_id))
                .clone()
        }

        /// Replace the vault with one whose broker is `broker`.
        pub(crate) fn memory_with_broker(
            &self,
            vault_id: Uuid,
            broker: Arc<dyn CredentialTokenBroker>,
        ) -> MemoryVault {
            let vault = MemoryVault::with_broker(vault_id, Some(broker));
            self.vaults.lock().unwrap().insert(vault_id, vault.clone());
            vault
        }

        /// A shared vault reachable by handle, wired as a deployment wires
        /// one: its broker refreshes OAuth credentials through `token_client` and
        /// mints GitHub App installation tokens through `github`, over this
        /// vault's stores alone.
        pub(crate) fn shared_with_clients(
            &self,
            vault_id: Uuid,
            handle: &str,
            token_client: Arc<dyn OAuthTokenClient>,
            github: Arc<dyn GitHubApiClient>,
        ) -> MemoryVault {
            let credentials = Arc::new(InMemoryCredentialStore::new());
            let providers = Arc::new(InMemoryCredentialProviderStore::new());
            let secrets = Arc::new(InMemorySecretStore::new());
            let bundle = Arc::new(VaultCredentials::from_stores(
                vault_id,
                VaultStores {
                    credentials: credentials.clone(),
                    providers: providers.clone(),
                    secrets: secrets.clone(),
                    clients: Arc::new(credentials::InMemoryOAuthClientStore::new()),
                    locks: Arc::new(InMemoryCredentialLocks::new()),
                },
                token_client,
                github,
            ));
            let vault = MemoryVault {
                credentials,
                providers,
                secrets,
                bundle,
            };
            self.vaults.lock().unwrap().insert(vault_id, vault.clone());
            self.handles
                .lock()
                .unwrap()
                .insert(handle.to_owned(), vault_id);
            vault
        }

        /// A shared vault reachable by handle.
        pub(crate) fn shared(&self, vault_id: Uuid, handle: &str) -> MemoryVault {
            self.handles
                .lock()
                .unwrap()
                .insert(handle.to_owned(), vault_id);
            self.memory(vault_id)
        }

        /// The universe's list: its own vault, then `shared` in order.
        pub(crate) fn attach(&self, universe_id: Uuid, shared: &[Uuid]) {
            let mut list = vec![universe_id];
            list.extend_from_slice(shared);
            self.memory(universe_id);
            self.lists.lock().unwrap().insert(universe_id, list);
        }

        fn list(&self, universe_id: Uuid) -> Vec<Uuid> {
            self.lists
                .lock()
                .unwrap()
                .get(&universe_id)
                .cloned()
                .unwrap_or_else(|| vec![universe_id])
        }
    }

    /// Declare `model:<provider_id>` in the vault with `key`, or without a
    /// key when `key` is `None`.
    pub(crate) async fn declare_model_key(
        vault: &MemoryVault,
        provider_id: &str,
        key: Option<&str>,
        status: CredentialProviderStatus,
    ) {
        let secret_id = SecretId::new(format!("authsec_{provider_id}"));
        if let Some(key) = key {
            vault
                .secrets
                .put_secret(PutSecretRecord {
                    secret_id: secret_id.clone(),
                    secret_kind: SECRET_KIND_MODEL_API_KEY.to_owned(),
                    value: SecretValue::new(key),
                    created_at_ms: 1,
                })
                .await
                .expect("put key");
        }
        vault
            .providers
            .create_credential_provider(CreateCredentialProviderRecord {
                provider_id: CredentialProviderId::new(model_auth_provider_id(provider_id)),
                display_name: None,
                config: CredentialProviderConfig::ModelApiKey(ModelApiKeyConfig::default()),
                credential_secret: key.map(|_| secret_id),
                status,
                bindable: None,
                created_at_ms: 1,
            })
            .await
            .expect("declare provider");
    }

    fn static_credential(credential_id: &str, secret_id: &str) -> CreateCredentialRecord {
        CreateCredentialRecord {
            credential_id: CredentialId::new(credential_id),
            provider_id: "static".to_owned(),
            provider_kind: CredentialProviderKind::StaticToken,
            exposure: CredentialExposure::Retrievable,
            created_by: api::Attribution::Local,
            display_name: None,
            subject_hint: None,
            scopes: Vec::new(),
            audience: None,
            access_token_secret: Some(SecretId::new(secret_id)),
            refresh_token_secret: None,
            oauth_client: None,
            expires_at_ms: None,
            status: CredentialStatus::Active,
            metadata: serde_json::Value::Object(Default::default()),
            created_at_ms: 1,
        }
    }

    /// Store a retrievable static token credential `credential_id` with `token`.
    pub(crate) async fn put_static_token(vault: &MemoryVault, credential_id: &str, token: &str) {
        let secret_id = format!("authsec_{credential_id}");
        vault
            .secrets
            .put_secret(PutSecretRecord {
                secret_id: SecretId::new(secret_id.clone()),
                secret_kind: SECRET_KIND_STATIC_TOKEN.to_owned(),
                value: SecretValue::new(token),
                created_at_ms: 1,
            })
            .await
            .expect("put token");
        vault
            .credentials
            .create_credential(static_credential(credential_id, &secret_id))
            .await
            .expect("create credential");
    }

    fn store_error(error: CredentialRegistryError) -> VaultLookupError {
        VaultLookupError::Store {
            message: error.to_string(),
        }
    }

    #[async_trait]
    impl VaultDirectory for MemoryVaults {
        fn vault(&self, vault_id: Uuid) -> Arc<VaultCredentials> {
            self.memory(vault_id).bundle
        }

        async fn universe_vaults(&self, universe_id: Uuid) -> Result<Vec<Uuid>, VaultLookupError> {
            Ok(self.list(universe_id))
        }

        async fn provider_vault(
            &self,
            universe_id: Uuid,
            provider_id: &CredentialProviderId,
        ) -> Result<Option<Uuid>, VaultLookupError> {
            for vault_id in self.list(universe_id) {
                match self
                    .memory(vault_id)
                    .providers
                    .read_credential_provider(provider_id)
                    .await
                {
                    Ok(_) => return Ok(Some(vault_id)),
                    Err(CredentialRegistryError::ProviderNotFound { .. }) => {}
                    Err(error) => return Err(store_error(error)),
                }
            }
            Ok(None)
        }

        async fn credential_vault(
            &self,
            universe_id: Uuid,
            credential_id: &CredentialId,
        ) -> Result<Option<Uuid>, VaultLookupError> {
            for vault_id in self.list(universe_id) {
                match self
                    .memory(vault_id)
                    .credentials
                    .read_credential(credential_id)
                    .await
                {
                    Ok(_) => return Ok(Some(vault_id)),
                    Err(CredentialRegistryError::CredentialNotFound { .. }) => {}
                    Err(error) => return Err(store_error(error)),
                }
            }
            Ok(None)
        }

        async fn vault_attached(
            &self,
            universe_id: Uuid,
            vault_id: Uuid,
        ) -> Result<bool, VaultLookupError> {
            Ok(self.list(universe_id).contains(&vault_id))
        }

        async fn resolve_shared_vault(&self, reference: &str) -> Result<Uuid, VaultLookupError> {
            let handles = self.handles.lock().unwrap();
            let found = match Uuid::parse_str(reference) {
                Ok(vault_id) => handles
                    .values()
                    .any(|id| *id == vault_id)
                    .then_some(vault_id),
                Err(_) => handles.get(reference).copied(),
            };
            found.ok_or_else(|| VaultLookupError::VaultNotFound {
                vault: reference.to_owned(),
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use credentials::CredentialProviderStatus;

    use super::testing::{MemoryVaults, declare_model_key, put_static_token};
    use super::*;

    fn uuid(n: u128) -> Uuid {
        Uuid::from_u128(n)
    }

    fn api_key(provider: &ResolvedModelProvider) -> &str {
        provider.auth.as_ref().expect("auth").value.expose()
    }

    #[tokio::test(flavor = "current_thread")]
    async fn the_own_vault_wins_over_shared_ones() {
        let (universe, shared) = (uuid(1), uuid(10));
        let vaults = MemoryVaults::new();
        declare_model_key(
            &vaults.memory(universe),
            "openai",
            Some("own-key"),
            CredentialProviderStatus::Active,
        )
        .await;
        declare_model_key(
            &vaults.shared(shared, "team"),
            "openai",
            Some("shared-key"),
            CredentialProviderStatus::Active,
        )
        .await;
        vaults.attach(universe, &[shared]);
        let providers = UniverseModelProviders::new(universe, Arc::new(vaults));

        let (vault_id, provider) = providers
            .resolve_with_vault("openai")
            .await
            .expect("resolve")
            .expect("found");
        assert_eq!(vault_id, universe);
        assert_eq!(api_key(&provider), "own-key");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_shared_vault_serves_a_provider_the_universe_lacks() {
        let (universe, shared) = (uuid(1), uuid(10));
        let vaults = MemoryVaults::new();
        declare_model_key(
            &vaults.shared(shared, "team"),
            "anthropic",
            Some("shared-key"),
            CredentialProviderStatus::Active,
        )
        .await;
        vaults.attach(universe, &[shared]);
        let providers = UniverseModelProviders::new(universe, Arc::new(vaults));

        let provider = providers
            .resolve_model_provider("anthropic")
            .await
            .expect("resolve")
            .expect("found");
        assert_eq!(api_key(&provider), "shared-key");
        assert_eq!(
            providers.provider_vault("anthropic").await.expect("lookup"),
            Some(shared)
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn list_order_decides_between_shared_vaults() {
        let (universe, first, second) = (uuid(1), uuid(10), uuid(11));
        let vaults = Arc::new(MemoryVaults::new());
        declare_model_key(
            &vaults.shared(first, "first"),
            "openai",
            Some("first-key"),
            CredentialProviderStatus::Active,
        )
        .await;
        declare_model_key(
            &vaults.shared(second, "second"),
            "openai",
            Some("second-key"),
            CredentialProviderStatus::Active,
        )
        .await;
        let providers = UniverseModelProviders::new(universe, vaults.clone());

        vaults.attach(universe, &[first, second]);
        let provider = providers
            .resolve_model_provider("openai")
            .await
            .expect("resolve")
            .expect("found");
        assert_eq!(api_key(&provider), "first-key");

        vaults.attach(universe, &[second, first]);
        let provider = providers
            .resolve_model_provider("openai")
            .await
            .expect("resolve")
            .expect("found");
        assert_eq!(api_key(&provider), "second-key");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn an_unusable_own_record_stops_the_lookup() {
        let (universe, shared) = (uuid(1), uuid(10));
        let vaults = MemoryVaults::new();
        declare_model_key(
            &vaults.shared(shared, "team"),
            "openai",
            Some("shared-key"),
            CredentialProviderStatus::Active,
        )
        .await;
        declare_model_key(
            &vaults.memory(universe),
            "openai",
            None,
            CredentialProviderStatus::Active,
        )
        .await;
        declare_model_key(
            &vaults.memory(universe),
            "router",
            Some("own-key"),
            CredentialProviderStatus::Disabled,
        )
        .await;
        declare_model_key(
            &vaults.shared(shared, "team"),
            "router",
            Some("shared-key"),
            CredentialProviderStatus::Active,
        )
        .await;
        vaults.attach(universe, &[shared]);
        let providers = UniverseModelProviders::new(universe, Arc::new(vaults));

        // Declared without its key: says so, never borrows the shared key.
        assert!(matches!(
            providers.resolve_model_provider("openai").await,
            Err(ProviderKeyError::KeyNotSet { .. })
        ));
        // Disabled: refused, never borrowed from the shared vault.
        assert!(matches!(
            providers.resolve_model_provider("router").await,
            Err(ProviderKeyError::NotUsable { .. })
        ));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_provider_in_no_vault_is_not_found() {
        let (universe, shared) = (uuid(1), uuid(10));
        let vaults = MemoryVaults::new();
        declare_model_key(
            &vaults.shared(shared, "team"),
            "openai",
            Some("shared-key"),
            CredentialProviderStatus::Active,
        )
        .await;
        // The shared vault exists but is not attached.
        vaults.attach(universe, &[]);
        let providers = UniverseModelProviders::new(universe, Arc::new(vaults));

        for provider_id in ["openai", "anthropic", "router"] {
            assert!(
                providers
                    .resolve_with_vault(provider_id)
                    .await
                    .expect("lookup")
                    .is_none(),
                "{provider_id}"
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn an_omitted_vault_resolves_to_the_first_that_holds_the_credential() {
        let (universe, shared) = (uuid(1), uuid(10));
        let vaults = MemoryVaults::new();
        put_static_token(&vaults.shared(shared, "team"), "tracker", "shared").await;
        vaults.attach(universe, &[shared]);
        let credential_id = CredentialId::new("tracker");

        assert_eq!(
            resolve_reference_vault(
                &vaults,
                universe,
                None,
                CredentialReference::Credential(&credential_id)
            )
            .await,
            Ok(shared)
        );

        put_static_token(&vaults.memory(universe), "tracker", "own").await;
        assert_eq!(
            resolve_reference_vault(
                &vaults,
                universe,
                None,
                CredentialReference::Credential(&credential_id)
            )
            .await,
            Ok(universe)
        );

        // In no vault: the own vault, whose read reports it missing.
        let missing = CredentialId::new("missing");
        assert_eq!(
            resolve_reference_vault(
                &vaults,
                universe,
                None,
                CredentialReference::Credential(&missing)
            )
            .await,
            Ok(universe)
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_named_vault_must_be_attached() {
        let (universe, attached, other) = (uuid(1), uuid(10), uuid(11));
        let vaults = MemoryVaults::new();
        vaults.shared(attached, "team");
        vaults.shared(other, "elsewhere");
        vaults.attach(universe, &[attached]);
        let provider_id = CredentialProviderId::new("model:openai");
        let reference = CredentialReference::Provider(&provider_id);

        for (given, expected) in [
            (attached.to_string(), attached),
            ("team".to_owned(), attached),
            (universe.to_string(), universe),
        ] {
            assert_eq!(
                resolve_reference_vault(&vaults, universe, Some(&given), reference).await,
                Ok(expected),
                "{given}"
            );
        }
        for given in [
            other.to_string(),
            "elsewhere".to_owned(),
            "unknown".to_owned(),
            // Another universe's own vault is never a shared vault.
            uuid(2).to_string(),
        ] {
            assert_eq!(
                resolve_reference_vault(&vaults, universe, Some(&given), reference).await,
                Err(ReferenceVaultError::NotAttached {
                    vault: given.clone()
                }),
                "{given}"
            );
        }
    }
}
