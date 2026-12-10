//! Broker-backed secret resolution for the worker LLM runtime.
//!
//! Adapts the credential vaults' token brokers to `llm-runtime`'s
//! [`SecretResolver`] boundary. Resolution runs only inside activity
//! execution; resolved values never enter Temporal history, harness events,
//! or persisted provider request blobs.

use std::sync::Arc;

use async_trait::async_trait;
use credentials::{
    CredentialBrokerError, CredentialHeaderError, CredentialId, CredentialProviderConfig,
    CredentialProviderId, CredentialProviderStatus, CredentialProviderStore,
    CredentialRegistryError, CredentialTokenBroker, RequestHeaderValue, SecretStore, TokenAudience,
    model_auth_provider_id,
};
use llm_runtime::provider_keys::{
    ModelProviderResolver, ProviderKeyError, ResolvedEndpoint, ResolvedModelProvider,
    ResolvedProviderAuth,
};
use llm_runtime::secrets::{
    EnvSecretResolver, ResolvedSecretValue, SECRET_NAMESPACE_ENV, SECRET_NAMESPACE_MCP_SERVER,
    SECRET_NAMESPACE_MCP_SERVER_HEADER, SecretRef, SecretResolveError, SecretResolver,
};
use mcp::{
    McpRegistryError, McpRegistryStore, McpServerAuthPolicy, McpServerId, McpServerRecord,
    McpServerStatus,
};
use uuid::Uuid;

use crate::credential_vaults::VaultDirectory;

/// Dispatches on `SecretRef.namespace`: `mcp_server` loads the configured
/// universe server's current credential and resolves it through the token broker
/// of the vault the server names; `mcp_server_header` does the same for one
/// of its credential headers; `env` falls back to environment variables for
/// development.
pub struct BrokerSecretResolver {
    vaults: Arc<dyn VaultDirectory>,
    mcp_servers: Arc<dyn McpRegistryStore>,
    env: EnvSecretResolver,
}

impl BrokerSecretResolver {
    pub fn new(vaults: Arc<dyn VaultDirectory>, mcp_servers: Arc<dyn McpRegistryStore>) -> Self {
        Self {
            vaults,
            mcp_servers,
            env: EnvSecretResolver,
        }
    }

    /// The broker of the vault a stored reference names. Every stored
    /// reference names its vault; one that does not cannot be resolved.
    fn broker(
        &self,
        secret_ref: &SecretRef,
        credential_id: &CredentialId,
        vault_id: Option<Uuid>,
    ) -> Result<Arc<dyn CredentialTokenBroker>, SecretResolveError> {
        let Some(vault_id) = vault_id else {
            return Err(SecretResolveError::Backend {
                namespace: secret_ref.namespace.clone(),
                id: secret_ref.id.clone(),
                message: format!("credential {credential_id} is stored without its vault"),
            });
        };
        Ok(self.vaults.vault(vault_id).broker().clone())
    }

    /// The server's live record, provided it is usable and still at the URL
    /// the value is about to be sent to.
    async fn live_server(
        &self,
        secret_ref: &SecretRef,
        server_id: &str,
        audience: Option<&str>,
    ) -> Result<McpServerRecord, SecretResolveError> {
        let backend = |message: String| SecretResolveError::Backend {
            namespace: secret_ref.namespace.clone(),
            id: secret_ref.id.clone(),
            message,
        };
        let server_id = McpServerId::try_new(server_id.to_owned())
            .map_err(|error| backend(format!("invalid MCP server id: {error}")))?;
        let Some(audience) = audience else {
            return Err(backend(format!(
                "{} resolution requires a target audience",
                secret_ref.namespace
            )));
        };
        let server =
            self.mcp_servers
                .read_server(&server_id)
                .await
                .map_err(|error| match error {
                    McpRegistryError::NotFound { .. } => SecretResolveError::NotFound {
                        namespace: secret_ref.namespace.clone(),
                        id: secret_ref.id.clone(),
                    },
                    other => backend(other.to_string()),
                })?;
        if server.server_url != audience {
            return Err(backend(
                "MCP server URL changed while resolving its credential".to_owned(),
            ));
        }
        if matches!(
            server.status,
            McpServerStatus::Disabled | McpServerStatus::NeedsAuthConfig
        ) {
            return Err(backend(format!(
                "MCP server {} is not usable: {:?}",
                server.server_id, server.status
            )));
        }
        Ok(server)
    }
}

#[async_trait]
impl SecretResolver for BrokerSecretResolver {
    async fn resolve(
        &self,
        secret_ref: &SecretRef,
        audience: Option<&str>,
    ) -> Result<ResolvedSecretValue, SecretResolveError> {
        match secret_ref.namespace.as_str() {
            SECRET_NAMESPACE_MCP_SERVER => {
                let server = self
                    .live_server(secret_ref, secret_ref.id.as_str(), audience)
                    .await?;
                let audience = server.server_url.as_str();
                let (credential_id, required) = match server.auth_policy {
                    McpServerAuthPolicy::None => (None, false),
                    McpServerAuthPolicy::OptionalBearer
                    | McpServerAuthPolicy::OptionalOAuth { .. } => {
                        (server.credential_id.clone(), false)
                    }
                    McpServerAuthPolicy::RequiredBearer
                    | McpServerAuthPolicy::RequiredOAuth { .. } => {
                        (server.credential_id.clone(), true)
                    }
                };
                let Some(credential_id) = credential_id else {
                    if required {
                        return Err(SecretResolveError::Backend {
                            namespace: secret_ref.namespace.clone(),
                            id: secret_ref.id.clone(),
                            message: format!(
                                "MCP server {} requires a credential",
                                server.server_id
                            ),
                        });
                    }
                    return Err(SecretResolveError::CredentialAbsent {
                        namespace: secret_ref.namespace.clone(),
                        id: secret_ref.id.clone(),
                    });
                };
                let broker = self.broker(secret_ref, &credential_id, server.credential_vault_id)?;
                let token = broker
                    .bearer_token(
                        &credential_id,
                        &TokenAudience::McpResource(audience.to_owned()),
                    )
                    .await
                    .map_err(|error| broker_error_to_resolve_error(secret_ref, error))?;
                Ok(ResolvedSecretValue::new(token.expose()))
            }
            SECRET_NAMESPACE_MCP_SERVER_HEADER => {
                let backend = |message: String| SecretResolveError::Backend {
                    namespace: secret_ref.namespace.clone(),
                    id: secret_ref.id.clone(),
                    message,
                };
                let Some((server_id, header)) = secret_ref.id.split_once('/') else {
                    return Err(backend(
                        "mcp_server_header ids are <server_id>/<header>".to_owned(),
                    ));
                };
                let server = self.live_server(secret_ref, server_id, audience).await?;
                let (credential_id, vault_id) = match server.headers.get(header) {
                    Some(RequestHeaderValue::Credential {
                        credential_id,
                        vault_id,
                    }) => (credential_id.clone(), *vault_id),
                    Some(RequestHeaderValue::Literal { .. }) => {
                        return Err(backend(format!(
                            "MCP header {header:?} is a plain value, not a credential"
                        )));
                    }
                    None => {
                        return Err(SecretResolveError::NotFound {
                            namespace: secret_ref.namespace.clone(),
                            id: secret_ref.id.clone(),
                        });
                    }
                };
                let broker = self.broker(secret_ref, &credential_id, vault_id)?;
                let value = credentials::resolve_credential_header(
                    broker.as_ref(),
                    &credential_id,
                    &TokenAudience::McpResource(server.server_url.clone()),
                )
                .await
                .map_err(|error| backend(format!("MCP header {header:?}: {error}")))?;
                // A resolved header value is printable ASCII; this boundary
                // carries it as text.
                let token = value
                    .to_str()
                    .map_err(|_| backend(format!("MCP header {header:?} is not text")))?;
                Ok(ResolvedSecretValue::new(token))
            }
            SECRET_NAMESPACE_ENV => self.env.resolve(secret_ref, audience).await,
            other => Err(SecretResolveError::UnsupportedNamespace {
                namespace: other.to_owned(),
            }),
        }
    }
}

/// Resolves the model providers of one vault from its `model:<provider_id>`
/// credential provider rows. An absent row resolves to `None`: the vault
/// does not hold the provider. A row that exists but is disabled, of the
/// wrong kind, missing its credential, or bound to an unusable credential fails
/// resolution. A universe looks a provider up through its vault list with
/// [`crate::credential_vaults::UniverseModelProviders`], which delegates to
/// this resolver of the first vault that holds it.
///
/// Two row kinds resolve a credential of their own: `model_api_key` reads the
/// row's encrypted credential secret (sent in the provider's native key
/// header), and `model_oauth` resolves the bound credential through the vault's
/// token broker (refresh included) and sends it as an OAuth bearer token. Any
/// kind with an endpoint also resolves the endpoint's credential headers
/// through the same broker, at every request: references inside a vault stay
/// inside it.
pub struct StoredModelProviderResolver {
    providers: Arc<dyn CredentialProviderStore>,
    secrets: Arc<dyn SecretStore>,
    broker: Arc<dyn CredentialTokenBroker>,
}

impl StoredModelProviderResolver {
    pub fn new(
        providers: Arc<dyn CredentialProviderStore>,
        secrets: Arc<dyn SecretStore>,
        broker: Arc<dyn CredentialTokenBroker>,
    ) -> Self {
        Self {
            providers,
            secrets,
            broker,
        }
    }
}

#[async_trait]
impl ModelProviderResolver for StoredModelProviderResolver {
    async fn resolve_model_provider(
        &self,
        provider_id: &str,
    ) -> Result<Option<ResolvedModelProvider>, ProviderKeyError> {
        let row_id = CredentialProviderId::try_new(model_auth_provider_id(provider_id)).map_err(
            |error| ProviderKeyError::Backend {
                provider_id: provider_id.to_owned(),
                message: format!("invalid model credential provider id: {error}"),
            },
        )?;
        let record = match self.providers.read_credential_provider(&row_id).await {
            Ok(record) => record,
            Err(CredentialRegistryError::ProviderNotFound { .. }) => return Ok(None),
            Err(error) => {
                return Err(ProviderKeyError::Backend {
                    provider_id: provider_id.to_owned(),
                    message: error.to_string(),
                });
            }
        };
        if record.status != CredentialProviderStatus::Active {
            return Err(ProviderKeyError::NotUsable {
                provider_id: provider_id.to_owned(),
                message: format!("credential provider {row_id} is {:?}", record.status),
            });
        }
        match &record.config {
            CredentialProviderConfig::ModelApiKey(config) => {
                // Declared before its key was set: every use says where to
                // set it.
                let Some(secret_id) = &record.credential_secret else {
                    return Err(ProviderKeyError::KeyNotSet {
                        provider_id: provider_id.to_owned(),
                        message: credentials::model_api_key_not_set_message(provider_id),
                    });
                };
                let (_, value) = self.secrets.read_secret(secret_id).await.map_err(|error| {
                    ProviderKeyError::Backend {
                        provider_id: provider_id.to_owned(),
                        message: format!("read credential secret: {error}"),
                    }
                })?;
                Ok(Some(ResolvedModelProvider {
                    auth: Some(ResolvedProviderAuth::api_key(value.expose())),
                    endpoint: self
                        .resolve_endpoint(provider_id, config.endpoint.as_ref())
                        .await?,
                }))
            }
            CredentialProviderConfig::ModelOAuth(config) => {
                let audience = config
                    .audience
                    .clone()
                    .unwrap_or_else(|| model_auth_provider_id(provider_id));
                let token = self
                    .broker
                    .bearer_token(
                        &config.credential_id,
                        &TokenAudience::ModelProvider(audience),
                    )
                    .await
                    .map_err(|error| match error {
                        CredentialBrokerError::Store { message } => ProviderKeyError::Backend {
                            provider_id: provider_id.to_owned(),
                            message,
                        },
                        other => ProviderKeyError::NotUsable {
                            provider_id: provider_id.to_owned(),
                            message: other.to_string(),
                        },
                    })?;
                let auth = ResolvedProviderAuth::bearer_for_audience(
                    token.expose(),
                    config.audience.clone(),
                );
                Ok(Some(ResolvedModelProvider {
                    auth: Some(auth),
                    endpoint: self
                        .resolve_endpoint(provider_id, config.endpoint.as_ref())
                        .await?,
                }))
            }
            CredentialProviderConfig::ModelEndpoint(config) => Ok(Some(ResolvedModelProvider {
                auth: None,
                endpoint: self
                    .resolve_endpoint(provider_id, Some(&config.endpoint))
                    .await?,
            })),
            other => Err(ProviderKeyError::NotUsable {
                provider_id: provider_id.to_owned(),
                message: format!(
                    "credential provider {row_id} is kind {:?}, not a model provider credential",
                    other.provider_kind()
                ),
            }),
        }
    }
}

impl StoredModelProviderResolver {
    /// The provider's endpoint with its extra headers. A header that names a
    /// credential is resolved now, beside the provider's own key, so every
    /// request sends the credential's current token and a revoked or deleted
    /// credential fails the request instead of sending a stale value.
    async fn resolve_endpoint(
        &self,
        provider_id: &str,
        endpoint: Option<&credentials::ModelEndpointConfig>,
    ) -> Result<Option<ResolvedEndpoint>, ProviderKeyError> {
        let Some(endpoint) = endpoint else {
            return Ok(None);
        };
        let invalid = |error: llm_clients::LlmApiError| ProviderKeyError::NotUsable {
            provider_id: provider_id.to_owned(),
            message: format!("invalid model endpoint: {error}"),
        };
        let literals = endpoint
            .headers
            .iter()
            .filter_map(|(name, value)| match value {
                RequestHeaderValue::Literal { value } => Some((name.clone(), value.clone())),
                RequestHeaderValue::Credential { .. } => None,
            })
            .collect();
        let mut resolved =
            ResolvedEndpoint::new(&endpoint.base_url, &literals, endpoint.api_kinds.clone())
                .map_err(invalid)?;
        // The token is sent to the endpoint, so a credential bound to an
        // audience must cover the endpoint's base URL.
        let audience = TokenAudience::ModelProvider(resolved.transport.base_url().to_string());
        for (name, value) in &endpoint.headers {
            // The credential is in this provider's vault: a model endpoint's
            // header never names another.
            let RequestHeaderValue::Credential { credential_id, .. } = value else {
                continue;
            };
            let value = credentials::resolve_credential_header(
                self.broker.as_ref(),
                credential_id,
                &audience,
            )
            .await
            .map_err(|error| match error {
                CredentialHeaderError::Store { message } => ProviderKeyError::Backend {
                    provider_id: provider_id.to_owned(),
                    message,
                },
                other => ProviderKeyError::NotUsable {
                    provider_id: provider_id.to_owned(),
                    message: format!("model endpoint header {name:?}: {other}"),
                },
            })?;
            resolved.transport = resolved
                .transport
                .with_credential_header(name, value)
                .map_err(invalid)?;
        }
        Ok(Some(resolved))
    }
}

pub type StoredProviderKeyResolver = StoredModelProviderResolver;

fn broker_error_to_resolve_error(
    secret_ref: &SecretRef,
    error: CredentialBrokerError,
) -> SecretResolveError {
    match error {
        CredentialBrokerError::CredentialNotFound { .. } => SecretResolveError::Backend {
            namespace: secret_ref.namespace.clone(),
            id: secret_ref.id.clone(),
            message: "MCP server is bound to a credential that no longer exists".to_owned(),
        },
        // This text can reach the model, so it names the credential and not the URL.
        CredentialBrokerError::AudienceMismatch { credential_id, .. } => {
            SecretResolveError::Backend {
                namespace: secret_ref.namespace.clone(),
                id: secret_ref.id.clone(),
                message: format!("credential {credential_id} does not cover this MCP server's URL"),
            }
        }
        other => SecretResolveError::Backend {
            namespace: secret_ref.namespace.clone(),
            id: secret_ref.id.clone(),
            message: other.to_string(),
        },
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use credentials::{
        CreateCredentialRecord, CredentialId, CredentialProviderKind, CredentialStatus,
        CredentialStore, InMemoryCredentialLocks, InMemoryCredentialStore, InMemorySecretStore,
        PutSecretRecord, RegistryTokenBroker, SECRET_KIND_STATIC_TOKEN, SecretId, SecretStore,
        SecretValue,
    };
    use mcp::{
        InMemoryMcpRegistryStore, McpApprovalPolicy, McpRegistryStore, McpServerAuthPolicy,
        McpServerId, McpServerStatus, PutMcpServerRecord, RemoteMcpTransport,
    };

    use super::*;

    use crate::credential_vaults::testing::MemoryVaults;

    /// The universe whose own vault the fixtures use.
    const UNIVERSE: Uuid = Uuid::from_u128(1);

    struct McpResolverFixture {
        resolver: BrokerSecretResolver,
        vaults: Arc<MemoryVaults>,
        credentials: Arc<InMemoryCredentialStore>,
        secrets: Arc<InMemorySecretStore>,
        mcp_servers: Arc<InMemoryMcpRegistryStore>,
    }

    fn static_credential(
        credential_id: &str,
        secret_id: &str,
        audience: Option<&str>,
    ) -> CreateCredentialRecord {
        CreateCredentialRecord {
            credential_id: CredentialId::new(credential_id),
            provider_id: "static".to_owned(),
            provider_kind: CredentialProviderKind::StaticToken,
            exposure: credentials::CredentialExposure::Brokered,
            created_by: api::Attribution::Local,
            display_name: None,
            subject_hint: None,
            scopes: Vec::new(),
            audience: audience.map(str::to_owned),
            access_token_secret: Some(SecretId::new(secret_id)),
            refresh_token_secret: None,
            oauth_client: None,
            expires_at_ms: None,
            status: CredentialStatus::Active,
            metadata: serde_json::Value::Object(Default::default()),
            created_at_ms: 10,
        }
    }

    async fn put_credential(
        credentials: &InMemoryCredentialStore,
        secrets: &InMemorySecretStore,
        credential_id: &str,
        token: &str,
        audience: Option<&str>,
    ) {
        let secret_id = credential_id.replacen("cred_", "authsec_", 1);
        credentials
            .create_credential(static_credential(credential_id, &secret_id, audience))
            .await
            .expect("create credential");
        secrets
            .put_secret(PutSecretRecord {
                secret_id: SecretId::new(secret_id),
                secret_kind: SECRET_KIND_STATIC_TOKEN.to_owned(),
                value: SecretValue::new(token),
                created_at_ms: 10,
            })
            .await
            .expect("put secret");
    }

    async fn resolver_with_credential(audience: Option<&str>) -> McpResolverFixture {
        let vaults = Arc::new(MemoryVaults::new());
        vaults.attach(UNIVERSE, &[]);
        let own = vaults.memory(UNIVERSE);
        let (credentials, secrets) = (own.credentials.clone(), own.secrets.clone());
        put_credential(&credentials, &secrets, "cred_1", "token-123", audience).await;
        let mcp_servers = Arc::new(InMemoryMcpRegistryStore::new());
        mcp_servers
            .put_server(
                PutMcpServerRecord {
                    server_id: McpServerId::new("crm"),
                    display_name: None,
                    server_url: "https://crm.example.com/mcp".to_owned(),
                    transport: RemoteMcpTransport::StreamableHttp,
                    default_server_label: "crm".to_owned(),
                    description: None,
                    allowed_tools: None,
                    execution: mcp::McpExecution::Provider,
                    exposure: mcp::McpExposure::Inject,
                    approval: McpApprovalPolicy::Never,
                    defer_loading: None,
                    allow_private_network: false,
                    auth_policy: McpServerAuthPolicy::RequiredBearer,
                    credential_id: Some(CredentialId::new("cred_1")),
                    credential_vault_id: Some(UNIVERSE),
                    headers: Default::default(),
                    status: McpServerStatus::Active,
                    now_ms: 10,
                },
                None,
            )
            .await
            .expect("put MCP server");
        let resolver = BrokerSecretResolver::new(vaults.clone(), mcp_servers.clone());
        McpResolverFixture {
            resolver,
            vaults,
            credentials,
            secrets,
            mcp_servers,
        }
    }

    fn mcp_server_ref(id: &str) -> SecretRef {
        SecretRef {
            namespace: SECRET_NAMESPACE_MCP_SERVER.to_owned(),
            id: id.to_owned(),
        }
    }

    #[tokio::test]
    async fn resolves_mcp_server_refs_through_the_bound_credential() {
        let fixture = resolver_with_credential(Some("https://crm.example.com")).await;

        let value = fixture
            .resolver
            .resolve(&mcp_server_ref("crm"), Some("https://crm.example.com/mcp"))
            .await
            .expect("resolve credential");

        assert_eq!(value.expose(), "token-123");
    }

    #[tokio::test]
    async fn requires_an_audience_for_mcp_server_refs() {
        let fixture = resolver_with_credential(None).await;

        let error = fixture
            .resolver
            .resolve(&mcp_server_ref("crm"), None)
            .await
            .expect_err("missing audience must fail");

        assert!(matches!(error, SecretResolveError::Backend { .. }));
    }

    #[tokio::test]
    async fn maps_unknown_mcp_servers_to_not_found() {
        let fixture = resolver_with_credential(None).await;

        let error = fixture
            .resolver
            .resolve(
                &mcp_server_ref("missing"),
                Some("https://crm.example.com/mcp"),
            )
            .await
            .expect_err("unknown credential must fail");

        assert!(matches!(error, SecretResolveError::NotFound { .. }));
    }

    #[tokio::test]
    async fn rejects_unknown_namespaces() {
        let fixture = resolver_with_credential(None).await;

        let error = fixture
            .resolver
            .resolve(
                &SecretRef {
                    namespace: "vault".to_owned(),
                    id: "x".to_owned(),
                },
                None,
            )
            .await
            .expect_err("unknown namespace must fail");

        assert!(matches!(
            error,
            SecretResolveError::UnsupportedNamespace { .. }
        ));
    }

    /// Rewrites the fixture's record, leaving everything else as it stands.
    async fn edit_crm_server(
        fixture: &McpResolverFixture,
        edit: impl FnOnce(&mut PutMcpServerRecord),
    ) {
        let current = fixture
            .mcp_servers
            .read_server(&McpServerId::new("crm"))
            .await
            .expect("read MCP server");
        let revision = current.revision;
        let mut record = PutMcpServerRecord {
            server_id: current.server_id,
            display_name: current.display_name,
            server_url: current.server_url,
            transport: current.transport,
            default_server_label: current.default_server_label,
            description: current.description,
            allowed_tools: current.allowed_tools,
            execution: current.execution,
            exposure: current.exposure,
            approval: current.approval,
            defer_loading: current.defer_loading,
            allow_private_network: current.allow_private_network,
            auth_policy: current.auth_policy,
            credential_id: current.credential_id,
            credential_vault_id: current.credential_vault_id,
            headers: current.headers,
            status: current.status,
            now_ms: 20,
        };
        edit(&mut record);
        fixture
            .mcp_servers
            .put_server(record, Some(revision))
            .await
            .expect("edit MCP server");
    }

    #[tokio::test]
    async fn the_record_decides_whether_a_credential_is_needed() {
        let fixture = resolver_with_credential(None).await;
        let secret_ref = mcp_server_ref("crm");
        let audience = "https://crm.example.com/mcp";

        edit_crm_server(&fixture, |record| {
            record.auth_policy = McpServerAuthPolicy::RequiredBearer;
            record.credential_id = None;
            record.credential_vault_id = None;
        })
        .await;
        let required = fixture
            .resolver
            .resolve(&secret_ref, Some(audience))
            .await
            .expect_err("a required credential must be there");
        assert!(matches!(required, SecretResolveError::Backend { .. }));

        edit_crm_server(&fixture, |record| {
            record.auth_policy = McpServerAuthPolicy::OptionalBearer;
        })
        .await;
        let optional = fixture
            .resolver
            .resolve(&secret_ref, Some(audience))
            .await
            .expect_err("no credential is bound");
        assert!(matches!(
            optional,
            SecretResolveError::CredentialAbsent { .. }
        ));

        edit_crm_server(&fixture, |record| {
            record.auth_policy = McpServerAuthPolicy::None;
        })
        .await;
        let none = fixture
            .resolver
            .resolve(&secret_ref, Some(audience))
            .await
            .expect_err("the policy takes no credential");
        assert!(matches!(none, SecretResolveError::CredentialAbsent { .. }));
    }

    #[tokio::test]
    async fn resolution_errors_never_echo_a_url_that_may_hold_a_token() {
        let fixture = resolver_with_credential(Some("https://crm.example.com/allowed")).await;
        let secret_ref = mcp_server_ref("crm");
        let token_url = "https://other.example.com/s/SECRET/mcp?api_key=SECRET";
        edit_crm_server(&fixture, |record| {
            record.server_url = token_url.to_owned();
        })
        .await;

        // The credential does not cover the record's new URL.
        let uncovered = fixture
            .resolver
            .resolve(&secret_ref, Some(token_url))
            .await
            .expect_err("audience mismatch");
        assert!(!uncovered.to_string().contains("SECRET"), "{uncovered}");

        // The record moved between the caller's read and this one.
        let moved = fixture
            .resolver
            .resolve(&secret_ref, Some("https://crm.example.com/s/SECRET"))
            .await
            .expect_err("URL moved");
        assert!(!moved.to_string().contains("SECRET"), "{moved}");
    }

    #[tokio::test]
    async fn mcp_server_rebinding_is_observed_without_changing_the_runtime_reference() {
        let fixture = resolver_with_credential(Some("https://crm.example.com")).await;
        let secret_ref = mcp_server_ref("crm");
        let audience = "https://crm.example.com/mcp";

        let initial = fixture
            .resolver
            .resolve(&secret_ref, Some(audience))
            .await
            .expect("resolve initial binding");
        assert_eq!(initial.expose(), "token-123");

        put_credential(
            &fixture.credentials,
            &fixture.secrets,
            "cred_2",
            "token-456",
            Some("https://crm.example.com"),
        )
        .await;

        edit_crm_server(&fixture, |record| {
            record.credential_id = Some(CredentialId::new("cred_2"));
        })
        .await;

        let rotated = fixture
            .resolver
            .resolve(&secret_ref, Some(audience))
            .await
            .expect("resolve replacement binding");
        assert_eq!(rotated.expose(), "token-456");
    }

    fn mcp_header_ref(id: &str) -> SecretRef {
        SecretRef {
            namespace: SECRET_NAMESPACE_MCP_SERVER_HEADER.to_owned(),
            id: id.to_owned(),
        }
    }

    /// Moves the fixture server to runtime execution with one credential
    /// header (bound to the fixture credential) and one plain header.
    async fn add_crm_headers(fixture: &McpResolverFixture) {
        edit_crm_server(fixture, |record| {
            record.execution = mcp::McpExecution::Runtime;
            record.headers.insert(
                "x-upstream-token".to_owned(),
                RequestHeaderValue::Credential {
                    credential_id: CredentialId::new("cred_1"),
                    vault_id: Some(UNIVERSE),
                },
            );
            record.headers.insert(
                "x-tenant".to_owned(),
                RequestHeaderValue::Literal {
                    value: "acme".to_owned(),
                },
            );
        })
        .await;
    }

    #[tokio::test]
    async fn resolves_mcp_header_refs_through_the_header_credential() {
        let fixture = resolver_with_credential(Some("https://crm.example.com")).await;
        add_crm_headers(&fixture).await;
        let audience = "https://crm.example.com/mcp";

        let value = fixture
            .resolver
            .resolve(&mcp_header_ref("crm/x-upstream-token"), Some(audience))
            .await
            .expect("resolve header credential");
        assert_eq!(value.expose(), "token-123");

        let literal = fixture
            .resolver
            .resolve(&mcp_header_ref("crm/x-tenant"), Some(audience))
            .await
            .expect_err("a plain header has no credential");
        assert!(matches!(literal, SecretResolveError::Backend { .. }));

        let missing = fixture
            .resolver
            .resolve(&mcp_header_ref("crm/x-other"), Some(audience))
            .await
            .expect_err("unknown header");
        assert!(matches!(missing, SecretResolveError::NotFound { .. }));

        let malformed = fixture
            .resolver
            .resolve(&mcp_header_ref("crm"), Some(audience))
            .await
            .expect_err("header refs name a header");
        assert!(matches!(malformed, SecretResolveError::Backend { .. }));

        let moved = fixture
            .resolver
            .resolve(
                &mcp_header_ref("crm/x-upstream-token"),
                Some("https://elsewhere.example.com/mcp"),
            )
            .await
            .expect_err("the value must go to the record's URL");
        assert!(matches!(moved, SecretResolveError::Backend { .. }));
    }

    #[tokio::test]
    async fn revoked_or_uncovering_header_credentials_fail() {
        let fixture = resolver_with_credential(Some("https://crm.example.com")).await;
        add_crm_headers(&fixture).await;
        let secret_ref = mcp_header_ref("crm/x-upstream-token");

        edit_crm_server(&fixture, |record| {
            record.server_url = "https://other.example.com/mcp".to_owned();
        })
        .await;
        let uncovered = fixture
            .resolver
            .resolve(&secret_ref, Some("https://other.example.com/mcp"))
            .await
            .expect_err("the credential's audience does not cover the new URL");
        assert!(matches!(uncovered, SecretResolveError::Backend { .. }));

        edit_crm_server(&fixture, |record| {
            record.server_url = "https://crm.example.com/mcp".to_owned();
        })
        .await;
        fixture
            .credentials
            .update_credential_status(&CredentialId::new("cred_1"), CredentialStatus::Revoked, 30)
            .await
            .expect("revoke credential");
        let revoked = fixture
            .resolver
            .resolve(&secret_ref, Some("https://crm.example.com/mcp"))
            .await
            .expect_err("a revoked credential is never sent");
        assert!(matches!(revoked, SecretResolveError::Backend { .. }));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_header_credential_that_is_not_a_header_value_is_refused_without_being_echoed() {
        let fixture = resolver_with_credential(None).await;
        add_crm_headers(&fixture).await;
        fixture
            .secrets
            .delete_secret(&SecretId::new("authsec_1"))
            .await
            .expect("drop the valid token");
        fixture
            .secrets
            .put_secret(PutSecretRecord {
                secret_id: SecretId::new("authsec_1"),
                secret_kind: SECRET_KIND_STATIC_TOKEN.to_owned(),
                value: SecretValue::new("s3cr3t\nvalue"),
                created_at_ms: 30,
            })
            .await
            .expect("replace secret");

        let error = fixture
            .resolver
            .resolve(
                &mcp_header_ref("crm/x-upstream-token"),
                Some("https://crm.example.com/mcp"),
            )
            .await
            .expect_err("invalid header value");
        assert!(matches!(error, SecretResolveError::Backend { .. }));
        assert!(!error.to_string().contains("s3cr3t"));
    }

    const NO_VALUE_YET: &str =
        "has no value yet; set it under Credentials or with lightspeed credential replace";

    /// Turns a token credential into one declared without its value.
    async fn clear_value(credentials: &InMemoryCredentialStore, credential_id: &str) {
        let credential_id = CredentialId::new(credential_id);
        let current = credentials
            .read_credential(&credential_id)
            .await
            .expect("read credential");
        credentials
            .update_token_credential(
                &credential_id,
                current.access_token_secret.as_ref(),
                credentials::TokenCredentialUpdate {
                    access_token_secret: None,
                    display_name: current.display_name,
                    subject_hint: current.subject_hint,
                    scopes: current.scopes,
                    audience: current.audience,
                    metadata: current.metadata,
                    expires_at_ms: current.expires_at_ms,
                    updated_at_ms: current.updated_at_ms,
                },
            )
            .await
            .expect("update")
            .expect("value cleared");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn mcp_credentials_without_a_value_say_so_when_used() {
        let fixture = resolver_with_credential(None).await;
        add_crm_headers(&fixture).await;
        clear_value(&fixture.credentials, "cred_1").await;
        let audience = Some("https://crm.example.com/mcp");

        let bearer = fixture
            .resolver
            .resolve(&mcp_server_ref("crm"), audience)
            .await
            .expect_err("no bearer value");
        let SecretResolveError::Backend { message, .. } = bearer else {
            panic!("unexpected error: {bearer:?}");
        };
        assert_eq!(message, format!("credential cred_1 {NO_VALUE_YET}"));

        let header = fixture
            .resolver
            .resolve(&mcp_header_ref("crm/x-upstream-token"), audience)
            .await
            .expect_err("no header value");
        let SecretResolveError::Backend { message, .. } = header else {
            panic!("unexpected error: {header:?}");
        };
        assert_eq!(
            message,
            format!("MCP header \"x-upstream-token\": credential cred_1 {NO_VALUE_YET}")
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn model_endpoint_header_credentials_without_a_value_say_so_when_used() {
        let (resolver, credentials, _secrets) =
            endpoint_header_resolver("https://router.example/v1", None).await;
        clear_value(&credentials, "cred_router").await;

        let error = resolver
            .resolve_model_provider("router")
            .await
            .expect_err("no header value");
        let ProviderKeyError::NotUsable { message, .. } = error else {
            panic!("unexpected error: {error:?}");
        };
        assert_eq!(
            message,
            format!("model endpoint header \"x-api-key\": credential cred_router {NO_VALUE_YET}")
        );
    }

    /// Broker over empty stores: good enough for the api-key paths, which
    /// never consult it.
    fn empty_broker() -> Arc<dyn CredentialTokenBroker> {
        Arc::new(RegistryTokenBroker::new(
            Arc::new(InMemoryCredentialStore::new()),
            Arc::new(InMemorySecretStore::new()),
            Arc::new(InMemoryCredentialLocks::new()),
        ))
    }

    async fn provider_key_resolver(
        status: credentials::CredentialProviderStatus,
    ) -> StoredProviderKeyResolver {
        let providers = Arc::new(credentials::InMemoryCredentialProviderStore::new());
        let secrets = Arc::new(InMemorySecretStore::new());
        secrets
            .put_secret(PutSecretRecord {
                secret_id: SecretId::new("authsec_llm"),
                secret_kind: credentials::SECRET_KIND_MODEL_API_KEY.to_owned(),
                value: SecretValue::new("stored-api-key"),
                created_at_ms: 10,
            })
            .await
            .expect("put secret");
        providers
            .create_credential_provider(credentials::CreateCredentialProviderRecord {
                provider_id: CredentialProviderId::new(model_auth_provider_id("openai")),
                display_name: None,
                config: CredentialProviderConfig::ModelApiKey(
                    credentials::ModelApiKeyConfig::default(),
                ),
                credential_secret: Some(SecretId::new("authsec_llm")),
                status,
                bindable: None,
                created_at_ms: 10,
            })
            .await
            .expect("create provider");
        StoredProviderKeyResolver::new(providers, secrets, empty_broker())
    }

    #[tokio::test]
    async fn resolves_stored_llm_provider_keys() {
        let resolver = provider_key_resolver(CredentialProviderStatus::Active).await;

        let auth = resolver
            .resolve_model_provider("openai")
            .await
            .expect("resolve")
            .expect("auth present");

        let auth = auth.auth.expect("provider auth");
        assert_eq!(auth.value.expose(), "stored-api-key");
        assert_eq!(
            auth.scheme,
            llm_runtime::provider_keys::ProviderAuthScheme::ApiKey
        );
    }

    /// A vault without the row does not hold the provider; the universe's
    /// lookup moves on to its next vault.
    #[tokio::test]
    async fn absent_llm_provider_rows_resolve_to_none() {
        let resolver = provider_key_resolver(CredentialProviderStatus::Active).await;

        let key = resolver
            .resolve_model_provider("anthropic")
            .await
            .expect("resolve");

        assert!(key.is_none());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn credentialless_model_provider_resolves_its_endpoint_and_api_kinds() {
        let providers = Arc::new(credentials::InMemoryCredentialProviderStore::new());
        providers
            .create_credential_provider(credentials::CreateCredentialProviderRecord {
                provider_id: CredentialProviderId::new(model_auth_provider_id("ollama")),
                display_name: Some("Local Ollama".to_owned()),
                config: CredentialProviderConfig::ModelEndpoint(
                    credentials::ModelEndpointOnlyConfig {
                        endpoint: credentials::ModelEndpointConfig {
                            base_url: "http://127.0.0.1:11434/v1".to_owned(),
                            headers: std::collections::BTreeMap::from([(
                                "x-client".to_owned(),
                                RequestHeaderValue::Literal {
                                    value: "lightspeed".to_owned(),
                                },
                            )]),
                            api_kinds: vec!["openai:completions".to_owned()],
                        },
                    },
                ),
                credential_secret: None,
                status: CredentialProviderStatus::Active,
                bindable: None,
                created_at_ms: 10,
            })
            .await
            .expect("create provider");
        let resolver = StoredProviderKeyResolver::new(
            providers,
            Arc::new(InMemorySecretStore::new()),
            empty_broker(),
        );

        let provider = resolver
            .resolve_model_provider("ollama")
            .await
            .expect("resolve")
            .expect("provider");

        assert!(provider.auth.is_none());
        let endpoint = provider.endpoint.expect("endpoint");
        assert!(endpoint.api_kinds.contains_key("openai:completions"));
        assert_eq!(
            endpoint
                .transport
                .url("chat/completions")
                .expect("request URL")
                .as_str(),
            "http://127.0.0.1:11434/v1/chat/completions"
        );
        assert!(!format!("{:?}", endpoint.transport).contains("lightspeed"));
    }

    /// A credentialless endpoint whose `x-api-key` header names a static
    /// token, with the stores the test needs to change the token afterwards.
    async fn endpoint_header_resolver(
        base_url: &str,
        credential_audience: Option<&str>,
    ) -> (
        StoredProviderKeyResolver,
        Arc<InMemoryCredentialStore>,
        Arc<InMemorySecretStore>,
    ) {
        let providers = Arc::new(credentials::InMemoryCredentialProviderStore::new());
        let credentials = Arc::new(InMemoryCredentialStore::new());
        let secrets = Arc::new(InMemorySecretStore::new());
        credentials
            .create_credential(CreateCredentialRecord {
                credential_id: CredentialId::new("cred_router"),
                provider_id: "static".to_owned(),
                provider_kind: CredentialProviderKind::StaticToken,
                exposure: credentials::CredentialExposure::Brokered,
                created_by: api::Attribution::Local,
                display_name: None,
                subject_hint: None,
                scopes: Vec::new(),
                audience: credential_audience.map(str::to_owned),
                access_token_secret: Some(SecretId::new("authsec_router")),
                refresh_token_secret: None,
                oauth_client: None,
                expires_at_ms: None,
                status: CredentialStatus::Active,
                metadata: serde_json::Value::Object(Default::default()),
                created_at_ms: 10,
            })
            .await
            .expect("create credential");
        secrets
            .put_secret(PutSecretRecord {
                secret_id: SecretId::new("authsec_router"),
                secret_kind: SECRET_KIND_STATIC_TOKEN.to_owned(),
                value: SecretValue::new("router-token"),
                created_at_ms: 10,
            })
            .await
            .expect("put secret");
        providers
            .create_credential_provider(credentials::CreateCredentialProviderRecord {
                provider_id: CredentialProviderId::new(model_auth_provider_id("router")),
                display_name: None,
                config: CredentialProviderConfig::ModelEndpoint(
                    credentials::ModelEndpointOnlyConfig {
                        endpoint: credentials::ModelEndpointConfig {
                            base_url: base_url.to_owned(),
                            headers: std::collections::BTreeMap::from([
                                (
                                    "x-title".to_owned(),
                                    RequestHeaderValue::Literal {
                                        value: "Lightspeed".to_owned(),
                                    },
                                ),
                                (
                                    "x-api-key".to_owned(),
                                    RequestHeaderValue::Credential {
                                        credential_id: CredentialId::new("cred_router"),
                                        vault_id: None,
                                    },
                                ),
                            ]),
                            api_kinds: vec!["openai:completions".to_owned()],
                        },
                    },
                ),
                credential_secret: None,
                status: CredentialProviderStatus::Active,
                bindable: None,
                created_at_ms: 10,
            })
            .await
            .expect("create provider");
        let broker: Arc<dyn CredentialTokenBroker> = Arc::new(RegistryTokenBroker::new(
            credentials.clone(),
            secrets.clone(),
            Arc::new(InMemoryCredentialLocks::new()),
        ));
        (
            StoredProviderKeyResolver::new(providers, secrets.clone(), broker),
            credentials,
            secrets,
        )
    }

    #[tokio::test(flavor = "current_thread")]
    async fn endpoint_credential_headers_resolve_beside_plain_ones() {
        for credential_audience in [None, Some("https://router.example")] {
            let (resolver, _credentials, _secrets) =
                endpoint_header_resolver("https://router.example/v1", credential_audience).await;

            let provider = resolver
                .resolve_model_provider("router")
                .await
                .expect("resolve")
                .expect("provider");

            assert!(provider.auth.is_none());
            let endpoint = provider.endpoint.expect("endpoint");
            assert!(endpoint.transport.has_header("x-title"));
            assert!(endpoint.transport.has_header("x-api-key"));
            assert!(!format!("{:?}", endpoint.transport).contains("router-token"));
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn endpoint_credential_headers_fail_the_request_when_the_credential_cannot_be_used() {
        // Revoked after the provider was configured.
        let (resolver, credentials, _secrets) =
            endpoint_header_resolver("https://router.example/v1", None).await;
        credentials
            .update_credential_status(
                &CredentialId::new("cred_router"),
                CredentialStatus::Revoked,
                20,
            )
            .await
            .expect("revoke credential");
        assert!(matches!(
            resolver.resolve_model_provider("router").await,
            Err(ProviderKeyError::NotUsable { .. })
        ));

        // Bound to another host than the endpoint.
        let (resolver, _credentials, _secrets) =
            endpoint_header_resolver("https://router.example/v1", Some("https://other.example"))
                .await;
        assert!(matches!(
            resolver.resolve_model_provider("router").await,
            Err(ProviderKeyError::NotUsable { .. })
        ));

        let (resolver, _, _) = endpoint_header_resolver(
            "https://router.example/v1/../another-api",
            Some("https://router.example/v1"),
        )
        .await;
        assert!(matches!(
            resolver.resolve_model_provider("router").await,
            Err(ProviderKeyError::NotUsable { .. })
        ));

        // A token that is not a header value is refused without being echoed.
        let (resolver, _credentials, secrets) =
            endpoint_header_resolver("https://router.example/v1", None).await;
        secrets
            .delete_secret(&SecretId::new("authsec_router"))
            .await
            .expect("drop the valid token");
        secrets
            .put_secret(PutSecretRecord {
                secret_id: SecretId::new("authsec_router"),
                secret_kind: SECRET_KIND_STATIC_TOKEN.to_owned(),
                value: SecretValue::new("s3cr3t\nvalue"),
                created_at_ms: 30,
            })
            .await
            .expect("replace secret");
        let error = resolver
            .resolve_model_provider("router")
            .await
            .expect_err("invalid header value");
        assert!(matches!(error, ProviderKeyError::NotUsable { .. }));
        assert!(!error.to_string().contains("s3cr3t"));
    }

    #[tokio::test]
    async fn disabled_llm_provider_rows_fail_instead_of_falling_back() {
        let resolver = provider_key_resolver(CredentialProviderStatus::Disabled).await;

        let error = resolver
            .resolve_model_provider("openai")
            .await
            .expect_err("disabled provider must fail");

        assert!(matches!(error, ProviderKeyError::NotUsable { .. }));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_model_provider_without_its_key_says_where_to_set_it() {
        let providers = Arc::new(credentials::InMemoryCredentialProviderStore::new());
        providers
            .create_credential_provider(credentials::CreateCredentialProviderRecord {
                provider_id: CredentialProviderId::new(model_auth_provider_id("openai")),
                display_name: None,
                config: CredentialProviderConfig::ModelApiKey(
                    credentials::ModelApiKeyConfig::default(),
                ),
                credential_secret: None,
                status: CredentialProviderStatus::Active,
                bindable: None,
                created_at_ms: 10,
            })
            .await
            .expect("create provider");
        let resolver = StoredProviderKeyResolver::new(
            providers,
            Arc::new(InMemorySecretStore::new()),
            empty_broker(),
        );

        // The declared provider has no key yet; nothing else stands in.
        let error = resolver
            .resolve_model_provider("openai")
            .await
            .expect_err("no key to send");

        assert_eq!(
            error,
            ProviderKeyError::KeyNotSet {
                provider_id: "openai".to_owned(),
                message: "model provider openai has no API key yet; set it under Models".to_owned(),
            }
        );
        assert_eq!(
            error.to_string(),
            "model provider openai has no API key yet; set it under Models"
        );
    }

    #[tokio::test]
    async fn non_llm_provider_rows_fail_with_a_kind_error() {
        let providers = Arc::new(credentials::InMemoryCredentialProviderStore::new());
        let secrets = Arc::new(InMemorySecretStore::new());
        secrets
            .put_secret(PutSecretRecord {
                secret_id: SecretId::new("authsec_pem"),
                secret_kind: credentials::SECRET_KIND_GITHUB_APP_PRIVATE_KEY.to_owned(),
                value: SecretValue::new("pem"),
                created_at_ms: 10,
            })
            .await
            .expect("put secret");
        providers
            .create_credential_provider(credentials::CreateCredentialProviderRecord {
                provider_id: CredentialProviderId::new("model:openai"),
                display_name: None,
                config: CredentialProviderConfig::GitHubApp(credentials::GitHubAppConfig {
                    app_id: "12345".to_owned(),
                    api_base_url: "https://api.github.com".to_owned(),
                }),
                credential_secret: Some(SecretId::new("authsec_pem")),
                status: CredentialProviderStatus::Active,
                bindable: None,
                created_at_ms: 10,
            })
            .await
            .expect("create provider");
        let resolver = StoredProviderKeyResolver::new(providers, secrets, empty_broker());

        let error = resolver
            .resolve_model_provider("openai")
            .await
            .expect_err("non-llm provider row must fail");

        assert!(matches!(error, ProviderKeyError::NotUsable { .. }));
    }

    /// Build a resolver with a `model_oauth` row bound to a credential whose
    /// access token lives in the shared secret store.
    async fn model_oauth_resolver(
        credential_audience: Option<&str>,
        binding_audience: Option<&str>,
    ) -> StoredProviderKeyResolver {
        let providers = Arc::new(credentials::InMemoryCredentialProviderStore::new());
        let credentials = Arc::new(InMemoryCredentialStore::new());
        let secrets = Arc::new(InMemorySecretStore::new());
        credentials
            .create_credential(CreateCredentialRecord {
                credential_id: CredentialId::new("cred_model"),
                provider_id: "custom".to_owned(),
                provider_kind: CredentialProviderKind::CustomOAuth,
                exposure: credentials::CredentialExposure::Brokered,
                created_by: api::Attribution::Local,
                display_name: None,
                subject_hint: None,
                scopes: Vec::new(),
                audience: credential_audience.map(str::to_owned),
                access_token_secret: Some(SecretId::new("authsec_access")),
                refresh_token_secret: None,
                oauth_client: None,
                expires_at_ms: None,
                status: CredentialStatus::Active,
                metadata: serde_json::Value::Object(Default::default()),
                created_at_ms: 10,
            })
            .await
            .expect("create credential");
        secrets
            .put_secret(PutSecretRecord {
                secret_id: SecretId::new("authsec_access"),
                secret_kind: "auth.oauth.access_token".to_owned(),
                value: SecretValue::new("oauth-access-token"),
                created_at_ms: 10,
            })
            .await
            .expect("put secret");
        providers
            .create_credential_provider(credentials::CreateCredentialProviderRecord {
                provider_id: CredentialProviderId::new(model_auth_provider_id("anthropic")),
                display_name: None,
                config: CredentialProviderConfig::ModelOAuth(credentials::ModelOAuthConfig {
                    credential_id: CredentialId::new("cred_model"),
                    audience: binding_audience.map(str::to_owned),
                    endpoint: None,
                }),
                credential_secret: None,
                status: CredentialProviderStatus::Active,
                bindable: None,
                created_at_ms: 10,
            })
            .await
            .expect("create provider");
        let broker: Arc<dyn CredentialTokenBroker> = Arc::new(RegistryTokenBroker::new(
            credentials,
            secrets.clone(),
            Arc::new(InMemoryCredentialLocks::new()),
        ));
        StoredProviderKeyResolver::new(providers, secrets, broker)
    }

    #[tokio::test]
    async fn model_oauth_rows_resolve_credential_tokens_as_bearer_auth() {
        let resolver = model_oauth_resolver(
            Some("https://api.anthropic.com"),
            Some("https://api.anthropic.com"),
        )
        .await;

        let auth = resolver
            .resolve_model_provider("anthropic")
            .await
            .expect("resolve")
            .expect("auth present");

        let auth = auth.auth.expect("provider auth");
        assert!(matches!(
            auth.as_request_auth(),
            llm_clients::RequestAuth::ScopedBearer(_)
        ));
        assert_eq!(auth.value.expose(), "oauth-access-token");
        assert_eq!(
            auth.scheme,
            llm_runtime::provider_keys::ProviderAuthScheme::Bearer
        );
    }

    #[tokio::test]
    async fn model_oauth_bindings_without_audience_only_cover_unrestricted_credentials() {
        let resolver = model_oauth_resolver(None, None).await;
        let auth = resolver
            .resolve_model_provider("anthropic")
            .await
            .expect("resolve")
            .expect("auth present");
        let auth = auth.auth.expect("provider auth");
        assert_eq!(auth.value.expose(), "oauth-access-token");

        // An audience-bound credential must not resolve through an audience-less
        // binding: the sentinel `model:<provider_id>` is not a URL the credential
        // audience can cover.
        let resolver = model_oauth_resolver(Some("https://api.anthropic.com"), None).await;
        let error = resolver
            .resolve_model_provider("anthropic")
            .await
            .expect_err("audience-bound credential must fail without binding audience");
        assert!(matches!(error, ProviderKeyError::NotUsable { .. }));
    }

    #[tokio::test]
    async fn model_oauth_bindings_fail_on_audience_mismatch() {
        let resolver = model_oauth_resolver(
            Some("https://api.anthropic.com"),
            Some("https://api.openai.com"),
        )
        .await;

        let error = resolver
            .resolve_model_provider("anthropic")
            .await
            .expect_err("mismatched audience must fail");

        assert!(matches!(error, ProviderKeyError::NotUsable { .. }));
    }

    /// The fixture's server, switched to the credential `cred_1` of `vault`.
    async fn point_crm_at(fixture: &McpResolverFixture, vault_id: Uuid) {
        edit_crm_server(fixture, |record| {
            record.credential_vault_id = Some(vault_id);
        })
        .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn the_same_credential_id_in_two_vaults_resolves_by_the_vault_the_reference_names() {
        let fixture = resolver_with_credential(Some("https://crm.example.com")).await;
        let shared = Uuid::from_u128(10);
        let vault = fixture.vaults.shared(shared, "team");
        put_credential(
            &vault.credentials,
            &vault.secrets,
            "cred_1",
            "shared-token",
            Some("https://crm.example.com"),
        )
        .await;
        fixture.vaults.attach(UNIVERSE, &[shared]);
        let secret_ref = mcp_server_ref("crm");
        let audience = Some("https://crm.example.com/mcp");

        let own = fixture
            .resolver
            .resolve(&secret_ref, audience)
            .await
            .expect("own vault");
        assert_eq!(own.expose(), "token-123");

        point_crm_at(&fixture, shared).await;
        let from_shared = fixture
            .resolver
            .resolve(&secret_ref, audience)
            .await
            .expect("shared vault");
        assert_eq!(from_shared.expose(), "shared-token");

        // Headers follow the vault they name, too.
        edit_crm_server(&fixture, |record| {
            record.execution = mcp::McpExecution::Runtime;
            record.headers.insert(
                "x-own".to_owned(),
                RequestHeaderValue::Credential {
                    credential_id: CredentialId::new("cred_1"),
                    vault_id: Some(UNIVERSE),
                },
            );
            record.headers.insert(
                "x-shared".to_owned(),
                RequestHeaderValue::Credential {
                    credential_id: CredentialId::new("cred_1"),
                    vault_id: Some(shared),
                },
            );
        })
        .await;
        for (header, token) in [("x-own", "token-123"), ("x-shared", "shared-token")] {
            let value = fixture
                .resolver
                .resolve(&mcp_header_ref(&format!("crm/{header}")), audience)
                .await
                .expect("header");
            assert_eq!(value.expose(), token, "{header}");
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_shared_brokered_credential_is_refused_outside_its_audience() {
        let fixture = resolver_with_credential(None).await;
        let shared = Uuid::from_u128(10);
        let vault = fixture.vaults.shared(shared, "team");
        put_credential(
            &vault.credentials,
            &vault.secrets,
            "cred_1",
            "shared-token",
            Some("https://crm.example.com"),
        )
        .await;
        fixture.vaults.attach(UNIVERSE, &[shared]);
        point_crm_at(&fixture, shared).await;
        edit_crm_server(&fixture, |record| {
            record.server_url = "https://other.example.com/mcp".to_owned();
        })
        .await;

        let error = fixture
            .resolver
            .resolve(
                &mcp_server_ref("crm"),
                Some("https://other.example.com/mcp"),
            )
            .await
            .expect_err("the shared credential does not cover this URL");
        let SecretResolveError::Backend { message, .. } = error else {
            panic!("unexpected error: {error:?}");
        };
        assert_eq!(
            message,
            "credential cred_1 does not cover this MCP server's URL"
        );
    }
}
