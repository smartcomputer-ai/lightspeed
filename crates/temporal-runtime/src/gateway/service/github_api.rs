//! GitHub App provider and installation API helpers.
//!
//! The private key in `providers/create` params is the third deliberate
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

/// A provider as `providers/create` registers it: a kind that
/// takes a secret arrives with it.
pub(super) fn credential_provider_create_draft(
    params: CredentialProviderCreateParams,
    now_ms: i64,
) -> Result<CredentialProviderCreateDraft, AgentApiError> {
    if params.secret.is_none() {
        match &params.config {
            api::CredentialProviderConfigInput::GitHubApp { .. } => {
                return Err(AgentApiError::invalid_request(
                    "github_app providers require the private key PEM as secret",
                ));
            }
            api::CredentialProviderConfigInput::ModelApiKey { .. } => {
                return Err(AgentApiError::invalid_request(
                    "model_api_key providers require the API key as secret",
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

/// Whether a provider kind holds a secret of its own.
fn takes_secret(config: &api::CredentialProviderConfigInput) -> bool {
    matches!(
        config,
        api::CredentialProviderConfigInput::GitHubApp { .. }
            | api::CredentialProviderConfigInput::ModelApiKey { .. }
    )
}

/// A provider's settings and, when one is given, its secret, each
/// validated; a kind that takes no secret refuses one. The record is not
/// validated as a whole, because a declaration that leaves the secret out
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
                .secret
                .map(|value| {
                    let private_key = credentials::SecretValue::new(value);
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
                .secret
                .map(|value| {
                    let api_key = credentials::SecretValue::new(value);
                    if api_key.expose().trim().is_empty() {
                        return Err(AgentApiError::invalid_request(
                            "model_api_key secret must not be empty",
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
            credential_id,
            audience,
            endpoint,
        } => {
            if params.secret.is_some() {
                return Err(AgentApiError::invalid_request(
                    "model_oauth providers bind a credential and accept no secret",
                ));
            }
            let credential_id =
                credentials::CredentialId::try_new(credential_id).map_err(|error| {
                    AgentApiError::invalid_request(format!("invalid credential id: {error}"))
                })?;
            let config =
                credentials::CredentialProviderConfig::ModelOAuth(credentials::ModelOAuthConfig {
                    credential_id,
                    audience,
                    endpoint: endpoint.map(model_endpoint_config).transpose()?,
                });
            (config, None)
        }
        api::CredentialProviderConfigInput::ModelEndpoint { endpoint } => {
            if params.secret.is_some() {
                return Err(AgentApiError::invalid_request(
                    "model_endpoint providers accept no secret",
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
        bindable: params.bindable,
        created_at_ms: now_ms,
    };
    Ok(CredentialProviderCreateDraft { secret, provider })
}

/// A provider as `providers/put` declares it, and whether the
/// declaration removes the stored secret. Validated as create validates,
/// so the rules cannot drift, except that the secret may be left out.
pub(super) fn credential_provider_put_draft(
    params: CredentialProviderPutParams,
    now_ms: i64,
) -> Result<(CredentialProviderCreateDraft, bool), AgentApiError> {
    if params.clear_secret {
        if params.secret.is_some() {
            return Err(AgentApiError::invalid_request(
                "secret and clearSecret are mutually exclusive",
            ));
        }
        if !takes_secret(&params.config) {
            return Err(AgentApiError::invalid_request(
                "clearSecret applies only to providers that take a secret (modelApiKey, githubApp)",
            ));
        }
    }
    let draft = credential_provider_draft(
        CredentialProviderCreateParams {
            vault: params.vault,
            provider_id: Some(params.provider_id),
            display_name: params.display_name,
            config: params.config,
            secret: params.secret,
            bindable: params.bindable,
        },
        now_ms,
    )?;
    Ok((draft, params.clear_secret))
}

/// Apply a validated declaration of a provider (see
/// [`CredentialProviderPutParams`]): create it when it is missing, a model
/// API key provider without its key when none is given; otherwise rewrite it
/// where it differs. The secret is managed apart from the settings: one
/// left out is kept, `clear_secret` removes it, and a given one is
/// stored when it differs from the stored one or the provider has none.
pub(super) async fn declare_credential_provider(
    providers: &dyn credentials::CredentialProviderStore,
    secrets: &dyn credentials::SecretStore,
    draft: CredentialProviderCreateDraft,
    clear_secret: bool,
    dry_run: bool,
    vault: credentials_api::ProviderVault,
) -> Result<CredentialProviderPutResponse, AgentApiError> {
    let provider_id = draft.provider.provider_id.clone();
    let current = match providers.read_credential_provider(&provider_id).await {
        Ok(record) => Some(record),
        Err(credentials::CredentialRegistryError::ProviderNotFound { .. }) => None,
        Err(error) => return Err(map_credential_error(error)),
    };
    let outcome = |record, created, secret_replaced| {
        Ok(CredentialProviderPutResponse {
            provider: credential_provider_view(record, vault.vault_id),
            created,
            secret_replaced,
        })
    };
    let Some(current) = current else {
        // Without a secret a model API key provider is created waiting
        // for its key; a GitHub App, which needs its private key, is refused.
        let created = draft
            .provider
            .clone()
            .into_record_with_bindable_default(vault.bindable_default);
        created.validate().map_err(map_credential_error)?;
        if dry_run {
            return outcome(created, true, false);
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
    // An unset `bindable` keeps the stored setting.
    let mut declared = draft.provider.into_replacement().into_record(&current);
    // A stored secret belongs to its kind: one kind's API key is never
    // kept as another's private key, and a kind that takes none drops it.
    let same_kind = current.provider_kind == declared.provider_kind;
    // The stored secret is compared here, where it can be read.
    let secret_replaced = match (&draft.secret, &current.credential_secret) {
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
        (None, stored) => stored.is_some() && (clear_secret || !same_kind),
    };
    let new_secret = draft.secret.filter(|_| secret_replaced);
    declared.credential_secret = match &new_secret {
        Some(secret) => Some(secret.secret_id.clone()),
        None if secret_replaced => None,
        None => current.credential_secret.clone(),
    };
    declared.validate().map_err(map_credential_error)?;
    let unchanged = !secret_replaced && {
        let mut same_time = declared.clone();
        same_time.updated_at_ms = current.updated_at_ms;
        same_time == current
    };
    if unchanged {
        return outcome(current, false, false);
    }
    if dry_run {
        return outcome(declared, false, secret_replaced);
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
        .replace_credential_provider(declared.into(), current.credential_secret.as_ref())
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
    if secret_replaced
        && let Some(old) = &current.credential_secret
        && let Err(error) = secrets.delete_secret(old).await
    {
        tracing::warn!(provider_id = %provider_id, %error, "could not delete a replaced provider credential");
    }
    outcome(record, false, secret_replaced)
}

/// A provider as reads return it, naming the vault that holds it.
pub(super) fn credential_provider_view(
    record: credentials::CredentialProviderRecord,
    vault_id: uuid::Uuid,
) -> api::CredentialProviderView {
    api::CredentialProviderView {
        vault: vault_id.to_string(),
        bindable: record.bindable,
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
                    credential_id: config.credential_id.as_str().to_owned(),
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
        has_secret: record.credential_secret.is_some(),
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
    // A provider's header uses a credential of the provider's own vault.
    if let Some(name) = request_header_vaults(&endpoint.headers).into_keys().next() {
        return Err(AgentApiError::invalid_request(format!(
            "model endpoint header {name} names a vault; a model provider's header uses a \
             credential in the provider's own vault"
        )));
    }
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

/// The installation a connect names: by id, by account login, or, with
/// neither, the App's only one. Both given must name the same installation.
pub(super) fn select_github_installation<'a>(
    installations: &'a [credentials::GitHubInstallation],
    provider_id: &str,
    installation_id: Option<i64>,
    account: Option<&str>,
) -> Result<&'a credentials::GitHubInstallation, AgentApiError> {
    let account = account.map(str::trim).filter(|account| !account.is_empty());
    if installation_id.is_none() && account.is_none() {
        return match installations {
            [only] => Ok(only),
            [] => Err(AgentApiError::not_found(format!(
                "github app {provider_id} has no installations; install it on a GitHub account first"
            ))),
            several => Err(AgentApiError::invalid_request(format!(
                "github app {provider_id} is installed on several accounts ({}); name one with account or installationId",
                several
                    .iter()
                    .map(|installation| match &installation.account_login {
                        Some(login) => login.clone(),
                        None => format!("installation {}", installation.installation_id),
                    })
                    .collect::<Vec<_>>()
                    .join(", ")
            ))),
        };
    }
    installations
        .iter()
        .find(|installation| {
            installation_id.is_none_or(|id| installation.installation_id == id)
                && account.is_none_or(|account| {
                    installation
                        .account_login
                        .as_deref()
                        .is_some_and(|login| login.eq_ignore_ascii_case(account))
                })
        })
        .ok_or_else(|| {
            let named = match (installation_id, account) {
                (Some(id), Some(account)) => format!("installation {id} on account {account}"),
                (Some(id), None) => format!("installation {id}"),
                (None, Some(account)) => format!("an installation on account {account}"),
                (None, None) => unreachable!("checked above"),
            };
            AgentApiError::not_found(format!("github app {provider_id} has no {named}"))
        })
}

/// Draft an installation credential from a verified installation. The credential
/// represents the installation: no stored tokens, audience bound to the
/// API base URL, metadata carrying the installation facts.
pub(super) fn github_installation_credential_draft(
    provider: &credentials::CredentialProviderRecord,
    installation: &credentials::GitHubInstallation,
    credential_id: Option<String>,
    display_name: Option<String>,
    exposure: credentials::CredentialExposure,
    now_ms: i64,
) -> Result<credentials::CreateCredentialRecord, AgentApiError> {
    let credential_id = match credential_id {
        Some(credential_id) => parse_credential_id(credential_id)?,
        None => credentials::CredentialId::try_new(credentials::random_credential_id("cred_"))
            .map_err(|error| AgentApiError::internal(format!("generate credential id: {error}")))?,
    };
    let credentials::CredentialProviderConfig::GitHubApp(config) = &provider.config else {
        return Err(AgentApiError::rejected(format!(
            "credential provider {} is not a github_app provider",
            provider.provider_id
        )));
    };
    let metadata =
        credentials::GitHubInstallationCredentialMetadata::from_installation(installation)
            .to_json()
            .map_err(map_credential_error)?;
    let create = credentials::CreateCredentialRecord {
        credential_id,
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
        status: credentials::CredentialStatus::Active,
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

#[cfg(test)]
mod tests {
    use super::*;

    fn installation(installation_id: i64, login: &str) -> credentials::GitHubInstallation {
        credentials::GitHubInstallation {
            installation_id,
            account_login: Some(login.to_owned()),
            repository_selection: None,
            permissions: serde_json::Value::Null,
        }
    }

    fn selected(
        installations: &[credentials::GitHubInstallation],
        installation_id: Option<i64>,
        account: Option<&str>,
    ) -> Result<i64, api::AgentApiErrorKind> {
        select_github_installation(installations, "github-app:1", installation_id, account)
            .map(|installation| installation.installation_id)
            .map_err(|error| error.kind)
    }

    #[test]
    fn an_only_installation_needs_no_name() {
        assert_eq!(selected(&[installation(7, "acme")], None, None), Ok(7));
        assert_eq!(
            selected(&[], None, None),
            Err(api::AgentApiErrorKind::NotFound)
        );
    }

    #[test]
    fn several_installations_need_an_account_or_an_id() {
        let installations = [installation(7, "acme"), installation(8, "Widgets")];
        let error =
            select_github_installation(&installations, "github-app:1", None, None).unwrap_err();
        assert_eq!(error.kind, api::AgentApiErrorKind::InvalidRequest);
        assert!(error.message.contains("acme, Widgets"), "{}", error.message);
        assert_eq!(selected(&installations, None, Some("widgets")), Ok(8));
        assert_eq!(selected(&installations, Some(7), None), Ok(7));
        assert_eq!(selected(&installations, Some(8), Some("WIDGETS")), Ok(8));
    }

    #[test]
    fn a_name_that_matches_no_installation_is_not_found() {
        let installations = [installation(7, "acme"), installation(8, "widgets")];
        for (installation_id, account) in [
            (Some(9), None),
            (None, Some("other")),
            (Some(7), Some("widgets")),
        ] {
            assert_eq!(
                selected(&installations, installation_id, account),
                Err(api::AgentApiErrorKind::NotFound)
            );
        }
    }
}
