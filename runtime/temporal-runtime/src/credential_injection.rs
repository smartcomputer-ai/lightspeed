use std::{collections::BTreeMap, sync::Arc};

use async_trait::async_trait;
use credentials::{
    CredentialProviderKind, CredentialProviderStatus, CredentialRecord,
    DEFAULT_GITHUB_API_BASE_URL, TokenAudience,
};
use environment_protocol::{
    bytes::SecretString,
    data::{
        handshake::JobLimits,
        job::{
            CancelJobsParams, CancelJobsResponse, ReadJobsParams, ReadJobsResponse,
            StartJobsParams, StartJobsResponse,
        },
    },
};
use environments::{
    EnvironmentCredentialSource, EnvironmentCredentialSourceRefusal, EnvironmentCredentialStore,
    EnvironmentId, ListEnvironmentCredentials, require_bindable_credential,
    require_bindable_provider,
};
use store_pg::PgStore;
use thiserror::Error;

use crate::credential_vaults::VaultDirectory;
use tools::environment::{
    EnvironmentToolContext,
    jobs::{JobError, JobExecResult, JobExecutor},
    process::{
        ContinueProcessRequest, ProcessError, ProcessExecResult, ProcessExecutor, ProcessOutput,
        ProcessRequest,
    },
};

/// Resolves an environment's credential bindings to the values its
/// commands receive. Bindings belong to the universe; each names the vault
/// of its credential or provider, which serves it.
#[derive(Clone)]
pub(crate) struct EnvironmentCredentialResolver {
    credentials: Arc<dyn EnvironmentCredentialStore>,
    vaults: Arc<dyn VaultDirectory>,
}

impl EnvironmentCredentialResolver {
    pub(crate) fn new(
        credentials: Arc<dyn EnvironmentCredentialStore>,
        vaults: Arc<dyn VaultDirectory>,
    ) -> Self {
        Self {
            credentials,
            vaults,
        }
    }

    pub(crate) fn from_pg_store(store: Arc<PgStore>, vaults: Arc<dyn VaultDirectory>) -> Self {
        Self::new(store, vaults)
    }

    pub(crate) async fn resolve_secret_env(
        &self,
        environment_id: &EnvironmentId,
        explicit_env: &BTreeMap<String, String>,
    ) -> Result<BTreeMap<String, SecretString>, EnvironmentCredentialResolutionError> {
        let bindings = self
            .credentials
            .list_credentials(ListEnvironmentCredentials {
                environment_id: environment_id.clone(),
            })
            .await
            .map_err(|error| EnvironmentCredentialResolutionError::Store {
                message: error.to_string(),
            })?;

        let mut secret_env = BTreeMap::new();
        let mut resolved_sources: BTreeMap<EnvironmentCredentialSource, SecretString> =
            BTreeMap::new();
        for binding in bindings {
            if explicit_env.contains_key(&binding.env_name) {
                return Err(EnvironmentCredentialResolutionError::EnvCollision {
                    env_name: binding.env_name,
                });
            }
            let value = if let Some(value) = resolved_sources.get(&binding.source) {
                value.clone()
            } else {
                let value = self
                    .resolve_source(&binding.env_name, &binding.source, environment_id)
                    .await?;
                resolved_sources.insert(binding.source.clone(), value.clone());
                value
            };
            secret_env.insert(binding.env_name, value);
        }
        Ok(secret_env)
    }

    /// Resolves one binding to the plain value its command receives. The
    /// rules for what may be bound are checked again here, against the
    /// credential or provider as it is stored now: a binding is refused when it
    /// was made before a rule existed, and no change to a record after the
    /// binding can route a credential the rules keep in the runtime.
    async fn resolve_source(
        &self,
        env_name: &str,
        source: &EnvironmentCredentialSource,
        environment_id: &EnvironmentId,
    ) -> Result<SecretString, EnvironmentCredentialResolutionError> {
        let source_error = |message: String| EnvironmentCredentialResolutionError::Source {
            env_name: env_name.to_owned(),
            message,
        };
        let refused = |refusal| EnvironmentCredentialResolutionError::Refused {
            env_name: env_name.to_owned(),
            refusal,
        };
        let vault = self.vaults.vault(source.vault_id());
        match source {
            EnvironmentCredentialSource::Credential { credential_id, .. } => {
                let credential = vault
                    .credentials()
                    .read_credential(credential_id)
                    .await
                    .map_err(|error| source_error(error.to_string()))?;
                require_bindable_credential(&credential.credential_id, credential.exposure)
                    .map_err(refused)?;
                let audience = token_audience_for_credential(&credential, environment_id);
                let value = vault
                    .broker()
                    .bearer_token(credential_id, &audience)
                    .await
                    .map_err(|error| source_error(error.to_string()))?;
                Ok(SecretString::new(value.expose()))
            }
            EnvironmentCredentialSource::ProviderKey { provider_id, .. } => {
                let provider = vault
                    .providers()
                    .read_credential_provider(provider_id)
                    .await
                    .map_err(|error| source_error(error.to_string()))?;
                if provider.status != CredentialProviderStatus::Active {
                    return Err(source_error(format!(
                        "credential provider is not active: {provider_id}"
                    )));
                }
                require_bindable_provider(
                    &provider.provider_id,
                    provider.provider_kind,
                    provider.bindable,
                )
                .map_err(refused)?;
                // Only a model API key binds, and it may be declared before
                // its key is set.
                let Some(secret_id) = provider.credential_secret else {
                    return Err(source_error(credentials::model_api_key_not_set_message(
                        provider_id.as_str(),
                    )));
                };
                let (_, value) = vault
                    .secrets()
                    .read_secret(&secret_id)
                    .await
                    .map_err(|error| source_error(error.to_string()))?;
                Ok(SecretString::new(value.expose()))
            }
        }
    }

    pub(crate) fn wrap_context(
        &self,
        mut context: EnvironmentToolContext,
        environment_id: EnvironmentId,
    ) -> EnvironmentToolContext {
        if let Some(process) = context.process.take() {
            context.process = Some(Arc::new(CredentialInjectingProcessExecutor {
                inner: process,
                resolver: self.clone(),
                environment_id: environment_id.clone(),
            }));
        }
        if let Some(jobs) = context.jobs.take() {
            context.jobs = Some(Arc::new(CredentialInjectingJobExecutor {
                inner: jobs,
                resolver: self.clone(),
                environment_id,
            }));
        }
        context
    }
}

#[derive(Debug, Error)]
pub(crate) enum EnvironmentCredentialResolutionError {
    #[error("credential env collides with explicit env: {env_name}")]
    EnvCollision { env_name: String },

    #[error("credential source for env {env_name} failed: {message}")]
    Source { env_name: String, message: String },

    #[error("credential source for env {env_name} may not be bound into an environment: {refusal}")]
    Refused {
        env_name: String,
        refusal: EnvironmentCredentialSourceRefusal,
    },

    #[error("credential store failed: {message}")]
    Store { message: String },
}

struct CredentialInjectingProcessExecutor {
    inner: Arc<dyn ProcessExecutor>,
    resolver: EnvironmentCredentialResolver,
    environment_id: EnvironmentId,
}

#[async_trait]
impl ProcessExecutor for CredentialInjectingProcessExecutor {
    async fn run_process(&self, mut request: ProcessRequest) -> ProcessExecResult<ProcessOutput> {
        let secret_env = self
            .resolver
            .resolve_secret_env(&self.environment_id, &request.env)
            .await
            .map_err(|error| ProcessError::InvalidRequest {
                message: error.to_string(),
            })?;
        for (name, value) in secret_env {
            request.secret_env.insert(name, value);
        }
        self.inner.run_process(request).await
    }

    async fn continue_process(
        &self,
        request: ContinueProcessRequest,
    ) -> ProcessExecResult<ProcessOutput> {
        self.inner.continue_process(request).await
    }
}

struct CredentialInjectingJobExecutor {
    inner: Arc<dyn JobExecutor>,
    resolver: EnvironmentCredentialResolver,
    environment_id: EnvironmentId,
}

#[async_trait]
impl JobExecutor for CredentialInjectingJobExecutor {
    fn limits(&self) -> Option<JobLimits> {
        self.inner.limits()
    }

    async fn start_jobs(&self, mut request: StartJobsParams) -> JobExecResult<StartJobsResponse> {
        for job in &mut request.jobs {
            let secret_env = self
                .resolver
                .resolve_secret_env(&self.environment_id, &job.command.env)
                .await
                .map_err(|error| JobError::InvalidRequest {
                    message: error.to_string(),
                })?;
            job.command.secret_env.extend(secret_env);
        }
        self.inner.start_jobs(request).await
    }

    async fn read_jobs(&self, request: ReadJobsParams) -> JobExecResult<ReadJobsResponse> {
        self.inner.read_jobs(request).await
    }

    async fn cancel_jobs(&self, request: CancelJobsParams) -> JobExecResult<CancelJobsResponse> {
        self.inner.cancel_jobs(request).await
    }
}

fn token_audience_for_credential(
    credential: &CredentialRecord,
    environment_id: &EnvironmentId,
) -> TokenAudience {
    match credential.provider_kind {
        CredentialProviderKind::GitHubApp => TokenAudience::GitHubApi(
            credential
                .audience
                .clone()
                .unwrap_or_else(|| DEFAULT_GITHUB_API_BASE_URL.to_owned()),
        ),
        CredentialProviderKind::ModelOAuth => TokenAudience::ModelProvider(
            credential
                .audience
                .clone()
                .unwrap_or_else(|| format!("model:{}", credential.provider_id)),
        ),
        _ => TokenAudience::McpResource(
            credential
                .audience
                .clone()
                .unwrap_or_else(|| format!("environment:{}", environment_id.as_str())),
        ),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use async_trait::async_trait;
    use credentials::{
        CreateCredentialProviderRecord, CreateCredentialRecord, CredentialExposure, CredentialId,
        CredentialProviderConfig, CredentialProviderId, CredentialProviderStore, CredentialStore,
        CredentialTokenBroker, ModelApiKeyConfig, PutSecretRecord, SECRET_KIND_STATIC_TOKEN,
        SecretId, SecretStore, SecretValue,
    };
    use environments::{
        EnvironmentCredentialRecord, EnvironmentRegistryError, ListEnvironmentCredentials,
        PutEnvironmentCredential,
    };
    use uuid::Uuid;

    use super::*;
    use crate::credential_vaults::testing::{MemoryVault, MemoryVaults};

    /// The universe whose own vault the bindings use unless they name another.
    const UNIVERSE: Uuid = Uuid::from_u128(1);
    const SHARED: Uuid = Uuid::from_u128(10);

    struct FixedCredentialStore {
        credentials: Vec<EnvironmentCredentialRecord>,
    }

    #[async_trait]
    impl EnvironmentCredentialStore for FixedCredentialStore {
        async fn bind_credential(
            &self,
            _record: PutEnvironmentCredential,
        ) -> Result<EnvironmentCredentialRecord, EnvironmentRegistryError> {
            panic!("test credential store is read-only")
        }

        async fn list_credentials(
            &self,
            request: ListEnvironmentCredentials,
        ) -> Result<Vec<EnvironmentCredentialRecord>, EnvironmentRegistryError> {
            Ok(self
                .credentials
                .iter()
                .filter(|credential| credential.environment_id == request.environment_id)
                .cloned()
                .collect())
        }

        async fn unbind_credential(
            &self,
            _environment_id: &EnvironmentId,
            _env_name: &str,
        ) -> Result<EnvironmentCredentialRecord, EnvironmentRegistryError> {
            panic!("test credential store is read-only")
        }
    }

    const MODEL_PROVIDER: &str = "model:openai";

    /// Declare the model API key provider in `vault`, holding `key` when
    /// one is given.
    async fn declare_model_api_key(vault: &MemoryVault, key: Option<&str>, bindable: Option<bool>) {
        let secret_id = SecretId::new("secret_1");
        if let Some(key) = key {
            vault
                .secrets
                .put_secret(PutSecretRecord {
                    secret_id: secret_id.clone(),
                    secret_kind: SECRET_KIND_STATIC_TOKEN.to_owned(),
                    value: SecretValue::new(key),
                    created_at_ms: 1,
                })
                .await
                .expect("store secret");
        }
        vault
            .providers
            .create_credential_provider(CreateCredentialProviderRecord {
                provider_id: CredentialProviderId::new(MODEL_PROVIDER),
                display_name: None,
                config: CredentialProviderConfig::ModelApiKey(ModelApiKeyConfig::default()),
                credential_secret: key.map(|_| secret_id),
                status: CredentialProviderStatus::Active,
                bindable,
                created_at_ms: 1,
            })
            .await
            .expect("create model provider");
    }

    /// Vaults where the universe's own vault holds one active model API key
    /// provider whose key is `environment-token`.
    async fn model_api_key_vaults() -> Arc<MemoryVaults> {
        let vaults = Arc::new(MemoryVaults::new());
        vaults.attach(UNIVERSE, &[]);
        declare_model_api_key(&vaults.memory(UNIVERSE), Some("environment-token"), None).await;
        vaults
    }

    fn resolver(
        vaults: Arc<MemoryVaults>,
        credentials: Vec<EnvironmentCredentialRecord>,
    ) -> EnvironmentCredentialResolver {
        EnvironmentCredentialResolver::new(Arc::new(FixedCredentialStore { credentials }), vaults)
    }

    fn binding(
        environment_id: &EnvironmentId,
        env_name: &str,
        source: EnvironmentCredentialSource,
    ) -> EnvironmentCredentialRecord {
        EnvironmentCredentialRecord {
            environment_id: environment_id.clone(),
            env_name: env_name.to_owned(),
            source,
            created_at_ms: 1,
            updated_at_ms: 1,
        }
    }

    fn model_api_key_binding(environment_id: &EnvironmentId) -> EnvironmentCredentialRecord {
        binding(
            environment_id,
            "OPENAI_API_KEY",
            EnvironmentCredentialSource::ProviderKey {
                provider_id: CredentialProviderId::new(MODEL_PROVIDER),
                vault_id: UNIVERSE,
            },
        )
    }

    fn credential_binding(
        environment_id: &EnvironmentId,
        env_name: &str,
        credential_id: &str,
        vault_id: Uuid,
    ) -> EnvironmentCredentialRecord {
        binding(
            environment_id,
            env_name,
            EnvironmentCredentialSource::Credential {
                credential_id: CredentialId::new(credential_id),
                vault_id,
            },
        )
    }

    fn static_token_credential(
        credential_id: &str,
        exposure: CredentialExposure,
    ) -> CreateCredentialRecord {
        CreateCredentialRecord {
            credential_id: CredentialId::new(credential_id),
            provider_id: "static".to_owned(),
            provider_kind: CredentialProviderKind::StaticToken,
            exposure,
            created_by: api::Attribution::Local,
            display_name: None,
            subject_hint: None,
            scopes: Vec::new(),
            audience: None,
            access_token_secret: Some(SecretId::new(format!("{credential_id}_access"))),
            refresh_token_secret: None,
            oauth_client: None,
            expires_at_ms: None,
            status: credentials::CredentialStatus::Active,
            metadata: serde_json::Value::Object(Default::default()),
            created_at_ms: 1,
        }
    }

    /// A broker that returns one fixed token and counts how often it is asked.
    struct CountingBroker {
        token: &'static str,
        calls: std::sync::atomic::AtomicUsize,
    }

    impl CountingBroker {
        fn new(token: &'static str) -> Arc<Self> {
            Arc::new(Self {
                token,
                calls: std::sync::atomic::AtomicUsize::new(0),
            })
        }

        fn calls(&self) -> usize {
            self.calls.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl CredentialTokenBroker for CountingBroker {
        async fn bearer_token(
            &self,
            _credential_id: &CredentialId,
            _audience: &TokenAudience,
        ) -> Result<SecretValue, credentials::CredentialBrokerError> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(SecretValue::new(self.token))
        }
    }

    pub(crate) async fn model_api_key_resolver(
        environment_id: &EnvironmentId,
    ) -> EnvironmentCredentialResolver {
        resolver(
            model_api_key_vaults().await,
            vec![model_api_key_binding(environment_id)],
        )
    }

    pub(crate) async fn missing_model_api_key_resolver(
        environment_id: &EnvironmentId,
    ) -> EnvironmentCredentialResolver {
        let vaults = Arc::new(MemoryVaults::new());
        declare_model_api_key(&vaults.memory(UNIVERSE), None, None).await;
        resolver(vaults, vec![model_api_key_binding(environment_id)])
    }

    #[tokio::test(flavor = "current_thread")]
    async fn resolves_credentials_from_environment_without_session_scope() {
        let environment_id = EnvironmentId::new("environment_1");
        let resolver = model_api_key_resolver(&environment_id).await;

        let resolved = resolver
            .resolve_secret_env(&environment_id, &BTreeMap::new())
            .await
            .expect("resolve environment credentials");

        assert_eq!(resolved["OPENAI_API_KEY"].expose(), "environment-token");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn resolves_a_retrievable_credential_through_the_broker() {
        let environment_id = EnvironmentId::new("environment_1");
        let vaults = Arc::new(MemoryVaults::new());
        let broker = CountingBroker::new("credential-token");
        let own = vaults.memory_with_broker(UNIVERSE, broker.clone());
        own.credentials
            .create_credential(static_token_credential(
                "cred_repo",
                CredentialExposure::Retrievable,
            ))
            .await
            .expect("create credential");
        let resolver = resolver(
            vaults,
            vec![credential_binding(
                &environment_id,
                "GH_TOKEN",
                "cred_repo",
                UNIVERSE,
            )],
        );

        let resolved = resolver
            .resolve_secret_env(&environment_id, &BTreeMap::new())
            .await
            .expect("resolve retrievable credential");

        assert_eq!(resolved["GH_TOKEN"].expose(), "credential-token");
        assert_eq!(broker.calls(), 1);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_credential_resolves_through_the_vault_its_binding_names() {
        let environment_id = EnvironmentId::new("environment_1");
        let vaults = Arc::new(MemoryVaults::new());
        let own_broker = CountingBroker::new("own-token");
        let shared_broker = CountingBroker::new("shared-token");
        for (vault_id, broker) in [(UNIVERSE, &own_broker), (SHARED, &shared_broker)] {
            vaults
                .memory_with_broker(vault_id, broker.clone())
                .credentials
                .create_credential(static_token_credential(
                    "cred_repo",
                    CredentialExposure::Retrievable,
                ))
                .await
                .expect("create credential");
        }
        vaults.attach(UNIVERSE, &[SHARED]);
        // Two bindings of the same credential id in different vaults: neither
        // is mistaken for the other's already-resolved value.
        let resolver = resolver(
            vaults,
            vec![
                credential_binding(&environment_id, "OWN_TOKEN", "cred_repo", UNIVERSE),
                credential_binding(&environment_id, "SHARED_TOKEN", "cred_repo", SHARED),
                credential_binding(&environment_id, "AGAIN_TOKEN", "cred_repo", SHARED),
            ],
        );

        let resolved = resolver
            .resolve_secret_env(&environment_id, &BTreeMap::new())
            .await
            .expect("resolve both vaults");

        assert_eq!(resolved["OWN_TOKEN"].expose(), "own-token");
        assert_eq!(resolved["SHARED_TOKEN"].expose(), "shared-token");
        assert_eq!(resolved["AGAIN_TOKEN"].expose(), "shared-token");
        assert_eq!((own_broker.calls(), shared_broker.calls()), (1, 1));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_provider_that_is_not_bindable_is_refused_without_reading_its_key() {
        let environment_id = EnvironmentId::new("environment_1");
        let vaults = Arc::new(MemoryVaults::new());
        // The key is absent: a refusal after the read would surface as a
        // missing secret instead.
        let shared = vaults.shared(SHARED, "team");
        shared
            .providers
            .create_credential_provider(CreateCredentialProviderRecord {
                provider_id: CredentialProviderId::new(MODEL_PROVIDER),
                display_name: None,
                config: CredentialProviderConfig::ModelApiKey(ModelApiKeyConfig::default()),
                credential_secret: Some(SecretId::new("absent")),
                status: CredentialProviderStatus::Active,
                bindable: Some(false),
                created_at_ms: 1,
            })
            .await
            .expect("create model provider");
        vaults.attach(UNIVERSE, &[SHARED]);
        let resolver = resolver(
            vaults,
            vec![binding(
                &environment_id,
                "OPENAI_API_KEY",
                EnvironmentCredentialSource::ProviderKey {
                    provider_id: CredentialProviderId::new(MODEL_PROVIDER),
                    vault_id: SHARED,
                },
            )],
        );

        let error = resolver
            .resolve_secret_env(&environment_id, &BTreeMap::new())
            .await
            .expect_err("a provider kept from machines never reaches one");

        assert!(matches!(
            error,
            EnvironmentCredentialResolutionError::Refused {
                ref env_name,
                refusal: EnvironmentCredentialSourceRefusal::ProviderNotBindable { ref provider_id },
            } if env_name == "OPENAI_API_KEY" && provider_id.as_str() == MODEL_PROVIDER
        ));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_bound_model_provider_without_its_key_says_so_when_a_command_runs() {
        let environment_id = EnvironmentId::new("environment_1");
        let resolver = missing_model_api_key_resolver(&environment_id).await;

        let error = resolver
            .resolve_secret_env(&environment_id, &BTreeMap::new())
            .await
            .expect_err("no key to bind");

        let EnvironmentCredentialResolutionError::Source { env_name, message } = error else {
            panic!("unexpected error: {error:?}");
        };
        assert_eq!(env_name, "OPENAI_API_KEY");
        assert_eq!(
            message,
            "model provider openai has no API key yet; set it under Models"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_bound_credential_without_a_value_says_so_when_a_command_runs() {
        let environment_id = EnvironmentId::new("environment_1");
        let vaults = Arc::new(MemoryVaults::new());
        let mut credential =
            static_token_credential("tracker-token", CredentialExposure::Retrievable);
        credential.access_token_secret = None;
        vaults
            .memory(UNIVERSE)
            .credentials
            .create_credential(credential)
            .await
            .expect("create credential");
        let resolver = resolver(
            vaults,
            vec![credential_binding(
                &environment_id,
                "TRACKER_TOKEN",
                "tracker-token",
                UNIVERSE,
            )],
        );

        let error = resolver
            .resolve_secret_env(&environment_id, &BTreeMap::new())
            .await
            .expect_err("no value to bind");

        let EnvironmentCredentialResolutionError::Source { env_name, message } = error else {
            panic!("unexpected error: {error:?}");
        };
        assert_eq!(env_name, "TRACKER_TOKEN");
        assert_eq!(
            message,
            "credential tracker-token has no value yet; set it under Credentials or with lightspeed credential replace"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_bound_brokered_credential_is_refused_before_the_broker_is_asked() {
        let environment_id = EnvironmentId::new("environment_1");
        let vaults = Arc::new(MemoryVaults::new());
        let broker = CountingBroker::new("credential-token");
        vaults
            .memory_with_broker(UNIVERSE, broker.clone())
            .credentials
            .create_credential(static_token_credential(
                "cred_repo",
                CredentialExposure::Brokered,
            ))
            .await
            .expect("create credential");
        let resolver = resolver(
            vaults,
            vec![credential_binding(
                &environment_id,
                "GH_TOKEN",
                "cred_repo",
                UNIVERSE,
            )],
        );

        let error = resolver
            .resolve_secret_env(&environment_id, &BTreeMap::new())
            .await
            .expect_err("a brokered credential never reaches a machine");

        assert!(matches!(
            error,
            EnvironmentCredentialResolutionError::Refused {
                ref env_name,
                refusal: EnvironmentCredentialSourceRefusal::BrokeredCredential { ref credential_id },
            } if env_name == "GH_TOKEN" && credential_id.as_str() == "cred_repo"
        ));
        assert_eq!(broker.calls(), 0);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_bound_github_app_provider_is_refused_without_reading_its_key() {
        let environment_id = EnvironmentId::new("environment_1");
        let vaults = Arc::new(MemoryVaults::new());
        vaults
            .memory(UNIVERSE)
            .providers
            .create_credential_provider(CreateCredentialProviderRecord {
                provider_id: CredentialProviderId::new("github"),
                display_name: None,
                config: CredentialProviderConfig::GitHubApp(credentials::GitHubAppConfig {
                    app_id: "12345".to_owned(),
                    api_base_url: DEFAULT_GITHUB_API_BASE_URL.to_owned(),
                }),
                // The key is deliberately absent from the secret store: a
                // refusal that came after the read would surface as a
                // missing secret instead.
                credential_secret: Some(SecretId::new("authsec_github_key")),
                status: CredentialProviderStatus::Active,
                bindable: None,
                created_at_ms: 1,
            })
            .await
            .expect("create github app provider");
        let resolver = resolver(
            vaults,
            vec![binding(
                &environment_id,
                "GITHUB_APP_KEY",
                EnvironmentCredentialSource::ProviderKey {
                    provider_id: CredentialProviderId::new("github"),
                    vault_id: UNIVERSE,
                },
            )],
        );

        let error = resolver
            .resolve_secret_env(&environment_id, &BTreeMap::new())
            .await
            .expect_err("an App private key never reaches a machine");

        assert!(matches!(
            error,
            EnvironmentCredentialResolutionError::Refused {
                ref env_name,
                refusal: EnvironmentCredentialSourceRefusal::GitHubAppProvider { ref provider_id },
            } if env_name == "GITHUB_APP_KEY" && provider_id.as_str() == "github"
        ));
    }

    #[derive(Default)]
    struct RecordingJobExecutor {
        started: std::sync::Mutex<Vec<StartJobsParams>>,
    }

    #[async_trait]
    impl JobExecutor for RecordingJobExecutor {
        fn limits(&self) -> Option<JobLimits> {
            Some(JobLimits {
                max_read_bytes: 1024,
                max_request_jobs: 4,
                max_retained_output_bytes: 2048,
                record_retention_ms: 1,
                cancel_grace_ms: 1,
            })
        }

        async fn start_jobs(&self, request: StartJobsParams) -> JobExecResult<StartJobsResponse> {
            self.started.lock().unwrap().push(request);
            Err(JobError::Failed {
                message: "recorded".to_owned(),
            })
        }

        async fn read_jobs(&self, _request: ReadJobsParams) -> JobExecResult<ReadJobsResponse> {
            unreachable!("not read")
        }

        async fn cancel_jobs(
            &self,
            _request: CancelJobsParams,
        ) -> JobExecResult<CancelJobsResponse> {
            unreachable!("not cancelled")
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn job_wrapper_injects_credentials_into_each_command_and_keeps_limits() {
        let environment_id = EnvironmentId::new("environment_1");
        let resolver = resolver(
            model_api_key_vaults().await,
            vec![model_api_key_binding(&environment_id)],
        );
        let inner = Arc::new(RecordingJobExecutor::default());
        let wrapper = CredentialInjectingJobExecutor {
            inner: inner.clone(),
            resolver,
            environment_id,
        };
        assert_eq!(
            wrapper.limits().map(|limits| limits.max_request_jobs),
            Some(4)
        );

        let job = |job_id: &str| environment_protocol::data::job::JobSpec {
            job_id: environment_protocol::ids::JobId::new(job_id).unwrap(),
            name: None,
            command: environment_protocol::data::exec::CommandSpec {
                argv: vec!["true".to_owned()],
                cwd: None,
                env: BTreeMap::from([("CI".to_owned(), "1".to_owned())]),
                secret_env: BTreeMap::new(),
                input: Default::default(),
                timeout_ms: None,
            },
            depends_on: Vec::new(),
            dependency_policy: Default::default(),
            queue_key: None,
        };
        let _ = wrapper
            .start_jobs(StartJobsParams {
                request_id: environment_protocol::ids::JobRequestId::new("req-1").unwrap(),
                jobs: vec![job("a"), job("b")],
            })
            .await;

        let started = inner.started.lock().unwrap();
        for job in &started[0].jobs {
            assert_eq!(
                job.command.secret_env["OPENAI_API_KEY"].expose(),
                "environment-token"
            );
            assert_eq!(job.command.env["CI"], "1");
        }
    }

    #[test]
    fn default_credential_audience_is_environment_scoped() {
        let credential = CredentialRecord {
            credential_id: credentials::CredentialId::new("cred_1"),
            provider_id: "static".to_owned(),
            provider_kind: CredentialProviderKind::StaticToken,
            exposure: credentials::CredentialExposure::Retrievable,
            created_by: api::Attribution::Local,
            display_name: None,
            subject_hint: None,
            scopes: Vec::new(),
            audience: None,
            access_token_secret: None,
            refresh_token_secret: None,
            oauth_client: None,
            expires_at_ms: None,
            status: credentials::CredentialStatus::Active,
            metadata: serde_json::Value::Object(Default::default()),
            last_leased_at_ms: None,
            lease_count: 0,
            created_at_ms: 1,
            updated_at_ms: 1,
        };

        assert_eq!(
            token_audience_for_credential(&credential, &EnvironmentId::new("environment_1")),
            TokenAudience::McpResource("environment:environment_1".to_owned())
        );
    }
}
