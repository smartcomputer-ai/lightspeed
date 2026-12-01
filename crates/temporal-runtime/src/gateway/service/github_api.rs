//! GitHub App provider and installation API helpers.
//!
//! The private key in `credentials/providers/create` params is the third deliberate
//! inbound-plaintext path: it is validated (must parse as an RSA PEM) and
//! drafted into an encrypted secret record here, and never appears in views
//! or logs.

use super::*;

pub(super) fn parse_credential_provider_id(
    provider_id: String,
) -> Result<credentials::CredentialProviderId, AgentApiError> {
    credentials::CredentialProviderId::try_new(provider_id).map_err(|error| {
        AgentApiError::invalid_request(format!("invalid credential provider id: {error}"))
    })
}

pub(super) struct CredentialProviderCreateDraft {
    pub(super) secret: Option<credentials::PutSecretRecord>,
    pub(super) provider: credentials::CreateCredentialProviderRecord,
}

impl std::fmt::Debug for CredentialProviderCreateDraft {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CredentialProviderCreateDraft")
            .field("secret", &self.secret)
            .field("provider", &self.provider.provider_id)
            .finish()
    }
}

/// A provider as `credentials/providers/create` registers it: a kind that
/// takes a credential arrives with it.
pub(super) fn credential_provider_create_draft(
    params: CredentialProviderCreateParams,
    now_ms: i64,
) -> Result<CredentialProviderCreateDraft, AgentApiError> {
    if params.credential.is_none() {
        match &params.config {
            api::CredentialProviderConfigInput::GitHubApp { .. } => {
                return Err(AgentApiError::invalid_request(
                    "github_app providers require the private key PEM as credential",
                ));
            }
            api::CredentialProviderConfigInput::ModelApiKey { .. } => {
                return Err(AgentApiError::invalid_request(
                    "model_api_key providers require the API key as credential",
                ));
            }
            api::CredentialProviderConfigInput::ModelOAuth { .. }
            | api::CredentialProviderConfigInput::ModelEndpoint { .. } => {}
        }
    }
    let draft = credential_provider_draft(params, now_ms)?;
    draft
        .provider
        .clone()
        .into_record()
        .validate()
        .map_err(map_credential_error)?;
    Ok(draft)
}

/// Whether a provider kind holds a credential of its own.
fn takes_credential(config: &api::CredentialProviderConfigInput) -> bool {
    matches!(
        config,
        api::CredentialProviderConfigInput::GitHubApp { .. }
            | api::CredentialProviderConfigInput::ModelApiKey { .. }
    )
}

/// A provider's settings and, when one is given, its credential, each
/// validated; a kind that takes no credential refuses one. The record is not
/// validated as a whole, because a declaration that leaves the credential out
/// keeps the stored one: the caller validates the record it writes.
fn credential_provider_draft(
    params: CredentialProviderCreateParams,
    now_ms: i64,
) -> Result<CredentialProviderCreateDraft, AgentApiError> {
    let provider_id = match params.provider_id {
        Some(provider_id) => parse_credential_provider_id(params.config.registry_id(&provider_id))?,
        None => credentials::CredentialProviderId::try_new(credentials::random_credential_id(
            "authprovider_",
        ))
        .map_err(|error| {
            AgentApiError::internal(format!("generate credential provider id: {error}"))
        })?,
    };
    let sealed = |value: credentials::SecretValue, secret_kind: &str| {
        let secret_id =
            credentials::SecretId::try_new(credentials::random_credential_id("authsec_"))
                .map_err(|error| AgentApiError::internal(format!("generate secret id: {error}")))?;
        Ok::<_, AgentApiError>(credentials::PutSecretRecord {
            secret_id,
            secret_kind: secret_kind.to_owned(),
            value,
            created_at_ms: now_ms,
        })
    };

    let (config, secret) = match params.config {
        api::CredentialProviderConfigInput::GitHubApp {
            app_id,
            api_base_url,
        } => {
            let secret = params
                .credential
                .map(|credential| {
                    let private_key = credentials::SecretValue::new(credential);
                    // Fail at registration, not at mint time.
                    credentials::validate_github_app_private_key(&private_key)
                        .map_err(|error| AgentApiError::invalid_request(error.to_string()))?;
                    sealed(private_key, credentials::SECRET_KIND_GITHUB_APP_PRIVATE_KEY)
                })
                .transpose()?;
            let config =
                credentials::CredentialProviderConfig::GitHubApp(credentials::GitHubAppConfig {
                    app_id,
                    api_base_url: api_base_url
                        .unwrap_or_else(|| credentials::DEFAULT_GITHUB_API_BASE_URL.to_owned()),
                });
            (config, secret)
        }
        api::CredentialProviderConfigInput::ModelApiKey { endpoint } => {
            let secret = params
                .credential
                .map(|credential| {
                    let api_key = credentials::SecretValue::new(credential);
                    if api_key.expose().trim().is_empty() {
                        return Err(AgentApiError::invalid_request(
                            "model_api_key credential must not be empty",
                        ));
                    }
                    sealed(api_key, credentials::SECRET_KIND_MODEL_API_KEY)
                })
                .transpose()?;
            let config = credentials::CredentialProviderConfig::ModelApiKey(
                credentials::ModelApiKeyConfig {
                    endpoint: endpoint.map(model_endpoint_config).transpose()?,
                },
            );
            (config, secret)
        }
        api::CredentialProviderConfigInput::ModelOAuth {
            grant_id,
            audience,
            endpoint,
        } => {
            if params.credential.is_some() {
                return Err(AgentApiError::invalid_request(
                    "model_ocredential providers bind a grant and accept no credential",
                ));
            }
            let grant_id = credentials::CredentialGrantId::try_new(grant_id).map_err(|error| {
                AgentApiError::invalid_request(format!("invalid credential grant id: {error}"))
            })?;
            let config =
                credentials::CredentialProviderConfig::ModelOAuth(credentials::ModelOAuthConfig {
                    grant_id,
                    audience,
                    endpoint: endpoint.map(model_endpoint_config).transpose()?,
                });
            (config, None)
        }
        api::CredentialProviderConfigInput::ModelEndpoint { endpoint } => {
            if params.credential.is_some() {
                return Err(AgentApiError::invalid_request(
                    "model_endpoint providers accept no credential",
                ));
            }
            (
                credentials::CredentialProviderConfig::ModelEndpoint(
                    credentials::ModelEndpointOnlyConfig {
                        endpoint: model_endpoint_config(endpoint)?,
                    },
                ),
                None,
            )
        }
    };

    let provider = credentials::CreateCredentialProviderRecord {
        provider_id,
        display_name: params.display_name,
        config,
        credential_secret: secret.as_ref().map(|secret| secret.secret_id.clone()),
        status: credentials::CredentialProviderStatus::Active,
        created_at_ms: now_ms,
    };
    Ok(CredentialProviderCreateDraft { secret, provider })
}

/// A provider as `credentials/providers/put` declares it, and whether the
/// declaration removes the stored credential. Validated as create validates,
/// so the rules cannot drift, except that the credential may be left out.
pub(super) fn credential_provider_put_draft(
    params: CredentialProviderPutParams,
    now_ms: i64,
) -> Result<(CredentialProviderCreateDraft, bool), AgentApiError> {
    if params.clear_credential {
        if params.credential.is_some() {
            return Err(AgentApiError::invalid_request(
                "credential and clearCredential are mutually exclusive",
            ));
        }
        if !takes_credential(&params.config) {
            return Err(AgentApiError::invalid_request(
                "clearCredential applies only to providers that take a credential (modelApiKey, githubApp)",
            ));
        }
    }
    let draft = credential_provider_draft(
        CredentialProviderCreateParams {
            provider_id: Some(params.provider_id),
            display_name: params.display_name,
            config: params.config,
            credential: params.credential,
        },
        now_ms,
    )?;
    Ok((draft, params.clear_credential))
}

/// Apply a validated declaration of a provider (see
/// [`CredentialProviderPutParams`]): create it when it is missing, a model
/// API key provider without its key when none is given; otherwise rewrite it
/// where it differs. The credential is managed apart from the settings: one
/// left out is kept, `clear_credential` removes it, and a given one is
/// stored when it differs from the stored one or the provider has none.
pub(super) async fn declare_credential_provider(
    providers: &dyn credentials::CredentialProviderStore,
    secrets: &dyn credentials::SecretStore,
    draft: CredentialProviderCreateDraft,
    clear_credential: bool,
    dry_run: bool,
) -> Result<CredentialProviderPutResponse, AgentApiError> {
    let provider_id = draft.provider.provider_id.clone();
    let current = match providers.read_credential_provider(&provider_id).await {
        Ok(record) => Some(record),
        Err(credentials::CredentialRegistryError::ProviderNotFound { .. }) => None,
        Err(error) => return Err(map_credential_error(error)),
    };
    let outcome = |record, created, credential_replaced| {
        Ok(CredentialProviderPutResponse {
            provider: credential_provider_view(record),
            created,
            credential_replaced,
        })
    };
    let Some(current) = current else {
        // Without a credential a model API key provider is created waiting
        // for its key; a GitHub App, which needs its private key, is refused.
        draft
            .provider
            .clone()
            .into_record()
            .validate()
            .map_err(map_credential_error)?;
        if dry_run {
            return outcome(draft.provider.into_record(), true, false);
        }
        // The secret must exist before the provider row: credentials_providers
        // carries a foreign key into credentials_secrets.
        if let Some(secret) = &draft.secret {
            secrets
                .put_secret(secret.clone())
                .await
                .map_err(map_credential_error)?;
        }
        return match providers.create_credential_provider(draft.provider).await {
            Ok(record) => outcome(record, true, false),
            Err(error) => {
                if let Some(secret) = &draft.secret {
                    let _ = secrets.delete_secret(&secret.secret_id).await;
                }
                Err(map_credential_error(error))
            }
        };
    };
    let mut declared = draft.provider.into_record();
    declared.created_at_ms = current.created_at_ms;
    // A stored credential belongs to its kind: one kind's API key is never
    // kept as another's private key, and a kind that takes none drops it.
    let same_kind = current.provider_kind == declared.provider_kind;
    // The stored credential is compared here, where it can be read.
    let credential_replaced = match (&draft.secret, &current.credential_secret) {
        (Some(_), None) => true,
        (Some(supplied), Some(stored)) if same_kind => {
            let (_, stored) = secrets
                .read_secret(stored)
                .await
                .map_err(map_credential_error)?;
            credentials::secret_sha256_hex(stored.expose())
                != credentials::secret_sha256_hex(supplied.value.expose())
        }
        (Some(_), Some(_)) => true,
        (None, stored) => stored.is_some() && (clear_credential || !same_kind),
    };
    let new_secret = draft.secret.filter(|_| credential_replaced);
    declared.credential_secret = match &new_secret {
        Some(secret) => Some(secret.secret_id.clone()),
        None if credential_replaced => None,
        None => current.credential_secret.clone(),
    };
    declared.validate().map_err(map_credential_error)?;
    let unchanged = !credential_replaced && {
        let mut same_time = declared.clone();
        same_time.updated_at_ms = current.updated_at_ms;
        same_time == current
    };
    if unchanged {
        return outcome(current, false, false);
    }
    if dry_run {
        return outcome(declared, false, credential_replaced);
    }
    if let Some(secret) = &new_secret {
        secrets
            .put_secret(secret.clone())
            .await
            .map_err(map_credential_error)?;
    }
    // Write only if nobody changed the credential since the read (including
    // giving a provider without one its first), so two concurrent
    // declarations never strand each other's secrets.
    let written = providers
        .replace_credential_provider(declared, current.credential_secret.as_ref())
        .await;
    let record = match written {
        Ok(Some(record)) => record,
        other => {
            if let Some(secret) = &new_secret {
                let _ = secrets.delete_secret(&secret.secret_id).await;
            }
            return Err(match other {
                Ok(_) => AgentApiError::conflict(format!(
                    "credential provider {provider_id} was changed while it was being declared; retry"
                )),
                Err(error) => map_credential_error(error),
            });
        }
    };
    // The old credential is unreferenced now. A failed delete leaves an
    // unreachable sealed value behind, never a broken provider.
    if credential_replaced
        && let Some(old) = &current.credential_secret
        && let Err(error) = secrets.delete_secret(old).await
    {
        tracing::warn!(provider_id = %provider_id, %error, "could not delete a replaced provider credential");
    }
    outcome(record, false, credential_replaced)
}

pub(super) fn credential_provider_view(
    record: credentials::CredentialProviderRecord,
) -> api::CredentialProviderView {
    api::CredentialProviderView {
        provider_id: record.provider_id.as_str().to_owned(),
        provider_kind: api_credential_provider_kind(record.provider_kind),
        display_name: record.display_name,
        config: match record.config {
            credentials::CredentialProviderConfig::GitHubApp(config) => {
                api::CredentialProviderConfigView::GitHubApp {
                    app_id: config.app_id,
                    api_base_url: config.api_base_url,
                }
            }
            credentials::CredentialProviderConfig::ModelApiKey(config) => {
                api::CredentialProviderConfigView::ModelApiKey {
                    endpoint: config.endpoint.map(model_endpoint_view),
                }
            }
            credentials::CredentialProviderConfig::ModelOAuth(config) => {
                api::CredentialProviderConfigView::ModelOAuth {
                    grant_id: config.grant_id.as_str().to_owned(),
                    audience: config.audience,
                    endpoint: config.endpoint.map(model_endpoint_view),
                }
            }
            credentials::CredentialProviderConfig::ModelEndpoint(config) => {
                api::CredentialProviderConfigView::ModelEndpoint {
                    endpoint: model_endpoint_view(config.endpoint),
                }
            }
        },
        has_credential: record.credential_secret.is_some(),
        status: match record.status {
            credentials::CredentialProviderStatus::Active => api::CredentialProviderStatus::Active,
            credentials::CredentialProviderStatus::NeedsConfiguration => {
                api::CredentialProviderStatus::NeedsConfiguration
            }
            credentials::CredentialProviderStatus::Disabled => {
                api::CredentialProviderStatus::Disabled
            }
        },
        created_at_ms: record.created_at_ms,
        updated_at_ms: record.updated_at_ms,
    }
}

fn model_endpoint_config(
    endpoint: api::ModelEndpointConfig,
) -> Result<credentials::ModelEndpointConfig, AgentApiError> {
    Ok(credentials::ModelEndpointConfig {
        base_url: endpoint.base_url,
        headers: request_headers_from_api(
            &credentials::MODEL_ENDPOINT_HEADER_POLICY,
            endpoint.headers,
        )?,
        api_kinds: endpoint.api_kinds,
    })
}

fn model_endpoint_view(endpoint: credentials::ModelEndpointConfig) -> api::ModelEndpointConfig {
    api::ModelEndpointConfig {
        base_url: endpoint.base_url,
        headers: request_headers_view(endpoint.headers),
        api_kinds: endpoint.api_kinds,
    }
}

pub(super) fn github_installation_view(
    installation: &credentials::GitHubInstallation,
) -> api::GitHubInstallationView {
    api::GitHubInstallationView {
        installation_id: installation.installation_id,
        account_login: installation.account_login.clone(),
        repository_selection: installation.repository_selection.clone(),
        permissions: installation.permissions.clone(),
    }
}

/// Draft an installation grant from a verified installation. The grant
/// represents the installation: no stored tokens, audience bound to the
/// API base URL, metadata carrying the installation facts.
pub(super) fn github_installation_grant_draft(
    provider: &credentials::CredentialProviderRecord,
    installation: &credentials::GitHubInstallation,
    grant_id: Option<String>,
    display_name: Option<String>,
    exposure: credentials::CredentialGrantExposure,
    now_ms: i64,
) -> Result<credentials::CreateCredentialGrantRecord, AgentApiError> {
    let grant_id = match grant_id {
        Some(grant_id) => parse_credential_grant_id(grant_id)?,
        None => {
            credentials::CredentialGrantId::try_new(credentials::random_credential_id("authgrant_"))
                .map_err(|error| {
                    AgentApiError::internal(format!("generate credential grant id: {error}"))
                })?
        }
    };
    let credentials::CredentialProviderConfig::GitHubApp(config) = &provider.config else {
        return Err(AgentApiError::rejected(format!(
            "credential provider {} is not a github_app provider",
            provider.provider_id
        )));
    };
    let metadata = credentials::GitHubInstallationGrantMetadata::from_installation(installation)
        .to_json()
        .map_err(map_credential_error)?;
    let create = credentials::CreateCredentialGrantRecord {
        grant_id,
        provider_id: provider.provider_id.as_str().to_owned(),
        provider_kind: credentials::CredentialProviderKind::GitHubApp,
        exposure,
        created_by: crate::gateway::request_context::request_attribution()?,
        display_name,
        subject_hint: installation.account_login.clone(),
        scopes: Vec::new(),
        audience: Some(config.api_base_url.clone()),
        access_token_secret: None,
        refresh_token_secret: None,
        oauth_client: None,
        expires_at_ms: None,
        status: credentials::CredentialGrantStatus::Active,
        metadata,
        created_at_ms: now_ms,
    };
    create
        .clone()
        .into_record()
        .validate()
        .map_err(map_credential_error)?;
    Ok(create)
}

pub(super) fn map_github_app_error(error: credentials::GitHubAppError) -> AgentApiError {
    match error {
        credentials::GitHubAppError::Registry(error) => map_credential_error(error),
        credentials::GitHubAppError::InvalidPrivateKey { .. } => {
            AgentApiError::invalid_request(error.to_string())
        }
        other => AgentApiError::rejected(other.to_string()),
    }
}
