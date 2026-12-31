//! Generic credential provider configurations.
//!
//! One record shape serves every provider kind: non-secret, provider-specific
//! config is stored as JSON but decoded into the typed [`CredentialProviderConfig`]
//! enum at the store boundary, so consumers never touch raw JSON. The
//! load-bearing credential reference (for GitHub Apps: the private key) is a
//! typed field; `store-pg` backs it with a foreign key into
//! `credentials_secrets`. A model endpoint's extra request headers are the shared
//! configured request headers of [`crate::headers`]: a header holds a plain
//! value or names the credential whose token is sent, and `store-pg` keeps
//! them in a child table so a credential in use by a header cannot be deleted.

use async_trait::async_trait;
use std::collections::{BTreeMap, BTreeSet};

use reqwest::Url;
use serde::{Deserialize, Serialize};

use crate::{
    CredentialId, CredentialProviderId, CredentialProviderKind, CredentialRegistryError,
    RequestHeaderError, RequestHeaderPolicy, RequestHeaders, SecretId, validate_audience_url,
    validate_nonempty_optional, validate_nonnegative_i64, validate_token_component,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CredentialProviderStatus {
    #[default]
    Active,
    NeedsConfiguration,
    Disabled,
}

/// Typed, non-secret provider configuration. Stored as tagged JSON; new
/// providers add a variant here, not a table.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum CredentialProviderConfig {
    #[serde(rename = "github_app")]
    GitHubApp(GitHubAppConfig),
    #[serde(rename = "model_api_key")]
    ModelApiKey(ModelApiKeyConfig),
    #[serde(rename = "model_oauth")]
    ModelOAuth(ModelOAuthConfig),
    #[serde(rename = "model_endpoint")]
    ModelEndpoint(ModelEndpointOnlyConfig),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct GitHubAppConfig {
    /// GitHub's numeric app id (the JWT `iss` claim).
    pub app_id: String,
    /// REST API base URL; override for GitHub Enterprise Server.
    pub api_base_url: String,
}

/// Stored API key for a model provider. The key itself is the
/// provider row's credential secret; the config carries no secret material.
/// A provider may be declared before its key is set: until then the row has
/// no credential secret and every use of it fails. Rows use the `model:<provider_id>` provider-id convention, keyed off the
/// session's `ModelSelection.provider_id`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct ModelApiKeyConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<ModelEndpointConfig>,
}

/// Model provider authenticated by an OAuth credential. The referenced
/// credential's access token (refreshed by the broker as needed) authenticates
/// provider calls as an OAuth bearer token instead of an API key. The row
/// carries no credential secret of its own.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct ModelOAuthConfig {
    /// Credential whose access token authenticates calls to this provider.
    pub credential_id: CredentialId,
    /// Audience URL requested from the broker, typically the provider API
    /// base URL. When omitted, only audience-unrestricted credentials resolve.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audience: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<ModelEndpointConfig>,
}

/// An OpenAI-compatible endpoint and its transport metadata. The provider's
/// own credential remains in the provider row's encrypted secret or OAuth
/// credential; a header that carries a secret names a credential instead of
/// holding the value.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct ModelEndpointConfig {
    pub base_url: String,
    /// Extra request headers sent on every request to the endpoint, keyed by
    /// lowercased header name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: RequestHeaders,
    /// Explicitly admitted Lightspeed API kinds. Empty lists are rejected.
    pub api_kinds: Vec<String>,
}

/// What a model endpoint adds to the shared header rules: the names the
/// transport or the provider's own credential set. Configured headers never
/// override them, whatever their value source.
pub const MODEL_ENDPOINT_HEADER_POLICY: RequestHeaderPolicy = RequestHeaderPolicy {
    owner: "model endpoint",
    target: "the endpoint's base URL",
    reserved_names: &[
        "authorization",
        "connection",
        "content-type",
        "cookie",
        "host",
        "set-cookie",
        "transfer-encoding",
    ],
    reserved_prefixes: &[],
};

impl From<RequestHeaderError> for CredentialRegistryError {
    fn from(error: RequestHeaderError) -> Self {
        Self::InvalidInput {
            message: error.to_string(),
        }
    }
}

/// Credentialless OpenAI-compatible endpoint, primarily for loopback
/// Ollama/vLLM deployments.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct ModelEndpointOnlyConfig {
    pub endpoint: ModelEndpointConfig,
}

/// Provider-row id for a stored model provider credential:
/// `model:<provider_id>`.
pub fn model_auth_provider_id(provider_id: &str) -> String {
    format!("model:{provider_id}")
}

/// What every use of a model API key provider declared without its key says:
/// the provider is configured, and its key is set later. Takes the model
/// provider id (`openai`) or its row id (`model:openai`).
pub fn model_api_key_not_set_message(provider_id: &str) -> String {
    let provider_id = provider_id.strip_prefix("model:").unwrap_or(provider_id);
    format!("model provider {provider_id} has no API key yet; set it under Models")
}

impl CredentialProviderConfig {
    pub fn provider_kind(&self) -> CredentialProviderKind {
        match self {
            Self::GitHubApp(_) => CredentialProviderKind::GitHubApp,
            Self::ModelApiKey(_) => CredentialProviderKind::ModelApiKey,
            Self::ModelOAuth(_) => CredentialProviderKind::ModelOAuth,
            Self::ModelEndpoint(_) => CredentialProviderKind::ModelEndpoint,
        }
    }

    pub fn to_json(&self) -> Result<serde_json::Value, CredentialRegistryError> {
        serde_json::to_value(self).map_err(|error| CredentialRegistryError::Store {
            message: format!("encode credential provider config: {error}"),
        })
    }

    pub fn from_json(value: &serde_json::Value) -> Result<Self, CredentialRegistryError> {
        serde_json::from_value(value.clone()).map_err(|error| CredentialRegistryError::Store {
            message: format!("decode credential provider config: {error}"),
        })
    }

    /// The model endpoint this configuration carries, if any.
    pub fn model_endpoint(&self) -> Option<&ModelEndpointConfig> {
        match self {
            Self::GitHubApp(_) => None,
            Self::ModelApiKey(config) => config.endpoint.as_ref(),
            Self::ModelOAuth(config) => config.endpoint.as_ref(),
            Self::ModelEndpoint(config) => Some(&config.endpoint),
        }
    }

    pub fn model_endpoint_mut(&mut self) -> Option<&mut ModelEndpointConfig> {
        match self {
            Self::GitHubApp(_) => None,
            Self::ModelApiKey(config) => config.endpoint.as_mut(),
            Self::ModelOAuth(config) => config.endpoint.as_mut(),
            Self::ModelEndpoint(config) => Some(&mut config.endpoint),
        }
    }

    pub fn validate(&self) -> Result<(), CredentialRegistryError> {
        match self {
            Self::GitHubApp(config) => {
                validate_token_component("github app id", &config.app_id)?;
                if !config.app_id.chars().all(|ch| ch.is_ascii_digit()) {
                    return Err(CredentialRegistryError::InvalidInput {
                        message: format!("github app id must be numeric, got {:?}", config.app_id),
                    });
                }
                validate_audience_url(&config.api_base_url).map_err(|error| match error {
                    CredentialRegistryError::InvalidInput { message } => {
                        CredentialRegistryError::InvalidInput {
                            message: format!("api base url: {message}"),
                        }
                    }
                    other => other,
                })
            }
            Self::ModelApiKey(config) => validate_optional_model_endpoint(config.endpoint.as_ref()),
            Self::ModelOAuth(config) => {
                if let Some(audience) = &config.audience {
                    validate_audience_url(audience).map_err(|error| match error {
                        CredentialRegistryError::InvalidInput { message } => {
                            CredentialRegistryError::InvalidInput {
                                message: format!("model oauth audience: {message}"),
                            }
                        }
                        other => other,
                    })?;
                }
                validate_optional_model_endpoint(config.endpoint.as_ref())
            }
            Self::ModelEndpoint(config) => validate_model_endpoint(&config.endpoint),
        }
    }
}

fn validate_optional_model_endpoint(
    endpoint: Option<&ModelEndpointConfig>,
) -> Result<(), CredentialRegistryError> {
    endpoint.map_or(Ok(()), validate_model_endpoint)
}

fn validate_model_endpoint(endpoint: &ModelEndpointConfig) -> Result<(), CredentialRegistryError> {
    validate_audience_url(&endpoint.base_url).map_err(|error| match error {
        CredentialRegistryError::InvalidInput { message } => {
            CredentialRegistryError::InvalidInput {
                message: format!("model endpoint base URL: {message}"),
            }
        }
        other => other,
    })?;
    let url =
        Url::parse(&endpoint.base_url).map_err(|error| CredentialRegistryError::InvalidInput {
            message: format!("model endpoint base URL is invalid: {error}"),
        })?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err(CredentialRegistryError::InvalidInput {
            message: "model endpoint base URL must not include credentials".to_owned(),
        });
    }
    if url.fragment().is_some() || url.query().is_some() {
        return Err(CredentialRegistryError::InvalidInput {
            message: "model endpoint base URL must not include a query or fragment".to_owned(),
        });
    }
    match url.scheme() {
        "https" => {}
        "http" if is_loopback_host(url.host_str()) => {}
        "http" => {
            return Err(CredentialRegistryError::InvalidInput {
                message: "model endpoint base URL must use HTTPS; HTTP is allowed only for loopback hosts"
                    .to_owned(),
            });
        }
        scheme => {
            return Err(CredentialRegistryError::InvalidInput {
                message: format!("model endpoint URL scheme {scheme:?} is not supported"),
            });
        }
    }
    if endpoint.api_kinds.is_empty() {
        return Err(CredentialRegistryError::InvalidInput {
            message: "model endpoint api_kinds must contain at least one API kind".to_owned(),
        });
    }
    let mut kinds = BTreeSet::new();
    for kind in &endpoint.api_kinds {
        if !matches!(
            kind.as_str(),
            "openai:responses"
                | "openai:completions"
                | "openai:decisions"
                | "openai:images"
                | "openai:audio-transcriptions"
                | "openrouter:decisions"
                | "openrouter:images"
        ) {
            return Err(CredentialRegistryError::InvalidInput {
                message: format!("model endpoint API kind {kind:?} is not supported"),
            });
        }
        if !kinds.insert(kind) {
            return Err(CredentialRegistryError::InvalidInput {
                message: format!("model endpoint API kind {kind:?} is duplicated"),
            });
        }
    }
    MODEL_ENDPOINT_HEADER_POLICY.validate(&endpoint.headers)?;
    // A header's credential is always in the vault that holds the provider.
    if let Some(name) = endpoint
        .headers
        .iter()
        .find_map(|(name, value)| value.vault_id().map(|_| name))
    {
        return Err(CredentialRegistryError::InvalidInput {
            message: format!(
                "model endpoint header {name} names a vault; a model provider's header uses a \
                 credential in the provider's own vault"
            ),
        });
    }
    Ok(())
}

fn is_loopback_host(host: Option<&str>) -> bool {
    let Some(host) = host else {
        return false;
    };
    let host = host
        .strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
        .unwrap_or(host);
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|address| address.is_loopback())
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CredentialProviderRecord {
    pub provider_id: CredentialProviderId,
    pub provider_kind: CredentialProviderKind,
    pub display_name: Option<String>,
    pub config: CredentialProviderConfig,
    /// The provider's long-lived credential (for GitHub Apps: the private
    /// key), referenced by id — never the value.
    pub credential_secret: Option<SecretId>,
    pub status: CredentialProviderStatus,
    /// Whether a model API key provider's key may be bound into an
    /// environment, where its plain value reaches the machine's processes.
    /// A provider in a universe's own vault is bindable unless set otherwise;
    /// one in a shared vault is not.
    pub bindable: bool,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

impl CredentialProviderRecord {
    pub fn validate(&self) -> Result<(), CredentialRegistryError> {
        if self.provider_kind != self.config.provider_kind() {
            return Err(CredentialRegistryError::InvalidInput {
                message: format!(
                    "provider kind {:?} does not match config kind {:?}",
                    self.provider_kind,
                    self.config.provider_kind()
                ),
            });
        }
        validate_nonempty_optional("display_name", self.display_name.as_deref())?;
        self.config.validate()?;
        if matches!(
            self.config,
            CredentialProviderConfig::ModelApiKey(_)
                | CredentialProviderConfig::ModelOAuth(_)
                | CredentialProviderConfig::ModelEndpoint(_)
        ) && self
            .provider_id
            .as_str()
            .strip_prefix("model:")
            .is_none_or(str::is_empty)
        {
            return Err(CredentialRegistryError::InvalidInput {
                message: "model providers require a provider id of the form model:<provider_id>"
                    .to_owned(),
            });
        }
        if matches!(self.config, CredentialProviderConfig::GitHubApp(_))
            && self.credential_secret.is_none()
        {
            return Err(CredentialRegistryError::InvalidInput {
                message: "github_app providers require a private key credential".to_owned(),
            });
        }
        if matches!(self.config, CredentialProviderConfig::ModelOAuth(_))
            && self.credential_secret.is_some()
        {
            return Err(CredentialRegistryError::InvalidInput {
                message: "model_oauth providers bind a credential and carry no credential secret"
                    .to_owned(),
            });
        }
        if matches!(self.config, CredentialProviderConfig::ModelEndpoint(_))
            && self.credential_secret.is_some()
        {
            return Err(CredentialRegistryError::InvalidInput {
                message: "model_endpoint providers carry no credential secret".to_owned(),
            });
        }
        validate_nonnegative_i64(self.created_at_ms, "created_at_ms")?;
        validate_nonnegative_i64(self.updated_at_ms, "updated_at_ms")?;
        Ok(())
    }
}

/// Whether a provider is bindable when its writer leaves it unset, in a
/// universe's own vault. A shared vault defaults to false instead.
pub const OWN_VAULT_PROVIDER_BINDABLE_DEFAULT: bool = true;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateCredentialProviderRecord {
    pub provider_id: CredentialProviderId,
    pub display_name: Option<String>,
    pub config: CredentialProviderConfig,
    pub credential_secret: Option<SecretId>,
    pub status: CredentialProviderStatus,
    /// See [`CredentialProviderRecord::bindable`]. Unset takes the default of
    /// the vault the provider is created in.
    pub bindable: Option<bool>,
    pub created_at_ms: i64,
}

impl CreateCredentialProviderRecord {
    /// The record as created in a universe's own vault, where an unset
    /// `bindable` is true.
    pub fn into_record(self) -> CredentialProviderRecord {
        self.into_record_with_bindable_default(OWN_VAULT_PROVIDER_BINDABLE_DEFAULT)
    }

    /// The record as created in a vault whose default for an unset
    /// `bindable` is `bindable_default`.
    pub fn into_record_with_bindable_default(
        self,
        bindable_default: bool,
    ) -> CredentialProviderRecord {
        CredentialProviderRecord {
            provider_id: self.provider_id,
            provider_kind: self.config.provider_kind(),
            display_name: self.display_name,
            config: self.config,
            credential_secret: self.credential_secret,
            status: self.status,
            bindable: self.bindable.unwrap_or(bindable_default),
            created_at_ms: self.created_at_ms,
            updated_at_ms: self.created_at_ms,
        }
    }

    /// The same declaration as a replacement of an existing provider, made
    /// at `created_at_ms`. An unset `bindable` keeps the stored setting.
    pub fn into_replacement(self) -> ReplaceCredentialProviderRecord {
        ReplaceCredentialProviderRecord {
            provider_id: self.provider_id,
            display_name: self.display_name,
            config: self.config,
            credential_secret: self.credential_secret,
            status: self.status,
            bindable: self.bindable,
            updated_at_ms: self.created_at_ms,
        }
    }
}

/// A provider's new settings for
/// [`CredentialProviderStore::replace_credential_provider`]. The id names the
/// provider; its creation time stays.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplaceCredentialProviderRecord {
    pub provider_id: CredentialProviderId,
    pub display_name: Option<String>,
    pub config: CredentialProviderConfig,
    pub credential_secret: Option<SecretId>,
    pub status: CredentialProviderStatus,
    /// See [`CredentialProviderRecord::bindable`]. Unset keeps the stored
    /// setting.
    pub bindable: Option<bool>,
    pub updated_at_ms: i64,
}

impl ReplaceCredentialProviderRecord {
    /// The replaced record, given what the store holds now: the stored
    /// creation time, and the stored `bindable` when this leaves it unset.
    pub fn into_record(self, current: &CredentialProviderRecord) -> CredentialProviderRecord {
        CredentialProviderRecord {
            provider_id: self.provider_id,
            provider_kind: self.config.provider_kind(),
            display_name: self.display_name,
            config: self.config,
            credential_secret: self.credential_secret,
            status: self.status,
            bindable: self.bindable.unwrap_or(current.bindable),
            created_at_ms: current.created_at_ms,
            updated_at_ms: self.updated_at_ms,
        }
    }
}

impl From<CredentialProviderRecord> for ReplaceCredentialProviderRecord {
    /// Replace with exactly this record's settings, `bindable` included.
    fn from(record: CredentialProviderRecord) -> Self {
        Self {
            provider_id: record.provider_id,
            display_name: record.display_name,
            config: record.config,
            credential_secret: record.credential_secret,
            status: record.status,
            bindable: Some(record.bindable),
            updated_at_ms: record.updated_at_ms,
        }
    }
}

#[async_trait]
pub trait CredentialProviderStore: Send + Sync {
    async fn create_credential_provider(
        &self,
        record: CreateCredentialProviderRecord,
    ) -> Result<CredentialProviderRecord, CredentialRegistryError>;

    async fn read_credential_provider(
        &self,
        provider_id: &CredentialProviderId,
    ) -> Result<CredentialProviderRecord, CredentialRegistryError>;

    async fn list_credential_providers(
        &self,
    ) -> Result<Vec<CredentialProviderRecord>, CredentialRegistryError>;

    async fn delete_credential_provider(
        &self,
        provider_id: &CredentialProviderId,
    ) -> Result<CredentialProviderRecord, CredentialRegistryError>;

    /// Rewrite an existing provider in place (kind, display name, config,
    /// credential secret, status, `bindable` when given, `updated_at_ms`; the
    /// id and `created_at_ms` stay), only if it still references
    /// `expected_credential`. `Ok(None)` means another writer changed it
    /// first; the caller still owns any secret it stored for the replacement.
    async fn replace_credential_provider(
        &self,
        record: ReplaceCredentialProviderRecord,
        expected_credential: Option<&SecretId>,
    ) -> Result<Option<CredentialProviderRecord>, CredentialRegistryError>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        DEFAULT_GITHUB_API_BASE_URL, REQUEST_HEADER_VALUE_MAX_LEN, REQUEST_HEADERS_MAX,
        RequestHeaderValue,
    };

    fn github_config() -> CredentialProviderConfig {
        CredentialProviderConfig::GitHubApp(GitHubAppConfig {
            app_id: "12345".to_owned(),
            api_base_url: DEFAULT_GITHUB_API_BASE_URL.to_owned(),
        })
    }

    fn create_request() -> CreateCredentialProviderRecord {
        CreateCredentialProviderRecord {
            provider_id: CredentialProviderId::new("lightspeed-github"),
            display_name: Some("Lightspeed GitHub App".to_owned()),
            config: github_config(),
            credential_secret: Some(SecretId::new("authsec_key")),
            status: CredentialProviderStatus::Active,
            bindable: None,
            created_at_ms: 10,
        }
    }

    #[test]
    fn provider_records_validate_and_derive_kind() {
        let record = create_request().into_record();

        record.validate().expect("valid provider record");
        assert_eq!(record.provider_kind, CredentialProviderKind::GitHubApp);
    }

    #[test]
    fn bindable_takes_the_vault_default_when_unset_and_replace_keeps_it() {
        let own = create_request().into_record();
        assert!(own.bindable, "a universe's own vault binds by default");
        let shared = create_request().into_record_with_bindable_default(false);
        assert!(!shared.bindable, "a shared vault does not bind by default");
        let explicit = CreateCredentialProviderRecord {
            bindable: Some(true),
            ..create_request()
        }
        .into_record_with_bindable_default(false);
        assert!(
            explicit.bindable,
            "an explicit setting wins over the default"
        );

        let mut stored = shared.clone();
        stored.created_at_ms = 5;
        let mut replacement = ReplaceCredentialProviderRecord::from(own.clone());
        replacement.bindable = None;
        replacement.updated_at_ms = 20;
        let replaced = replacement.into_record(&stored);
        assert!(!replaced.bindable, "an unset bindable keeps the stored one");
        assert_eq!(replaced.created_at_ms, 5);
        assert_eq!(replaced.updated_at_ms, 20);

        let replaced = ReplaceCredentialProviderRecord::from(own).into_record(&stored);
        assert!(
            replaced.bindable,
            "a given bindable replaces the stored one"
        );
    }

    #[test]
    fn github_providers_require_a_credential() {
        let mut request = create_request();
        request.credential_secret = None;

        assert!(matches!(
            request.into_record().validate(),
            Err(CredentialRegistryError::InvalidInput { .. })
        ));
    }

    #[test]
    fn github_app_ids_must_be_numeric() {
        let config = CredentialProviderConfig::GitHubApp(GitHubAppConfig {
            app_id: "Iv23abc".to_owned(),
            api_base_url: DEFAULT_GITHUB_API_BASE_URL.to_owned(),
        });

        assert!(matches!(
            config.validate(),
            Err(CredentialRegistryError::InvalidInput { .. })
        ));
    }

    #[test]
    fn provider_configs_round_trip_through_tagged_json() {
        let config = github_config();

        let json = config.to_json().expect("encode config");
        assert_eq!(json["type"], "github_app");
        assert_eq!(json["app_id"], "12345");

        let decoded = CredentialProviderConfig::from_json(&json).expect("decode config");
        assert_eq!(decoded, config);
    }

    #[test]
    fn model_api_key_records_validate_and_derive_kind() {
        let record = CreateCredentialProviderRecord {
            provider_id: CredentialProviderId::new(model_auth_provider_id("openai")),
            display_name: None,
            config: CredentialProviderConfig::ModelApiKey(ModelApiKeyConfig::default()),
            credential_secret: Some(SecretId::new("authsec_key")),
            status: CredentialProviderStatus::Active,
            bindable: None,
            created_at_ms: 10,
        }
        .into_record();

        record.validate().expect("valid llm api key record");
        assert_eq!(record.provider_kind, CredentialProviderKind::ModelApiKey);
        assert_eq!(record.provider_id.as_str(), "model:openai");
    }

    #[test]
    fn a_model_api_key_provider_may_wait_for_its_key() {
        let record = CreateCredentialProviderRecord {
            provider_id: CredentialProviderId::new("model:openai"),
            display_name: None,
            config: CredentialProviderConfig::ModelApiKey(ModelApiKeyConfig::default()),
            credential_secret: None,
            status: CredentialProviderStatus::Active,
            bindable: None,
            created_at_ms: 10,
        }
        .into_record();

        record
            .validate()
            .expect("a model API key provider is declared before its key is set");
        assert_eq!(
            model_api_key_not_set_message("model:openai"),
            "model provider openai has no API key yet; set it under Models"
        );
        assert_eq!(
            model_api_key_not_set_message("openai"),
            model_api_key_not_set_message("model:openai")
        );
    }

    #[test]
    fn model_api_key_configs_round_trip_through_tagged_json() {
        let config = CredentialProviderConfig::ModelApiKey(ModelApiKeyConfig::default());

        let json = config.to_json().expect("encode config");
        assert_eq!(json["type"], "model_api_key");

        let decoded = CredentialProviderConfig::from_json(&json).expect("decode config");
        assert_eq!(decoded, config);
    }

    fn model_oauth_config(audience: Option<&str>) -> CredentialProviderConfig {
        CredentialProviderConfig::ModelOAuth(ModelOAuthConfig {
            credential_id: CredentialId::new("cred_1"),
            audience: audience.map(str::to_owned),
            endpoint: None,
        })
    }

    #[test]
    fn model_oauth_records_validate_and_derive_kind() {
        let record = CreateCredentialProviderRecord {
            provider_id: CredentialProviderId::new(model_auth_provider_id("anthropic")),
            display_name: None,
            config: model_oauth_config(Some("https://api.anthropic.com")),
            credential_secret: None,
            status: CredentialProviderStatus::Active,
            bindable: None,
            created_at_ms: 10,
        }
        .into_record();

        record.validate().expect("valid model oauth record");
        assert_eq!(record.provider_kind, CredentialProviderKind::ModelOAuth);
    }

    #[test]
    fn model_oauth_providers_reject_credential_secrets_and_bad_audiences() {
        let with_credential = CreateCredentialProviderRecord {
            provider_id: CredentialProviderId::new("model:anthropic"),
            display_name: None,
            config: model_oauth_config(None),
            credential_secret: Some(SecretId::new("authsec_key")),
            status: CredentialProviderStatus::Active,
            bindable: None,
            created_at_ms: 10,
        }
        .into_record();
        assert!(matches!(
            with_credential.validate(),
            Err(CredentialRegistryError::InvalidInput { .. })
        ));

        assert!(matches!(
            model_oauth_config(Some("not a url")).validate(),
            Err(CredentialRegistryError::InvalidInput { .. })
        ));
    }

    #[test]
    fn model_oauth_configs_round_trip_through_tagged_json() {
        let config = model_oauth_config(Some("https://api.anthropic.com"));

        let json = config.to_json().expect("encode config");
        assert_eq!(json["type"], "model_oauth");
        assert_eq!(json["credential_id"], "cred_1");

        let decoded = CredentialProviderConfig::from_json(&json).expect("decode config");
        assert_eq!(decoded, config);
    }

    fn literal(value: &str) -> RequestHeaderValue {
        RequestHeaderValue::Literal {
            value: value.to_owned(),
        }
    }

    fn credential(credential_id: &str) -> RequestHeaderValue {
        RequestHeaderValue::Credential {
            credential_id: CredentialId::new(credential_id),
            vault_id: None,
        }
    }

    fn endpoint(base_url: &str) -> ModelEndpointConfig {
        ModelEndpointConfig {
            base_url: base_url.to_owned(),
            headers: BTreeMap::from([("x-title".to_owned(), literal("Lightspeed"))]),
            api_kinds: vec!["openai:completions".to_owned()],
        }
    }

    #[test]
    fn model_endpoints_require_tls_except_for_loopback_and_reserve_transport_headers() {
        validate_model_endpoint(&endpoint("https://router.example/v1")).expect("HTTPS endpoint");
        validate_model_endpoint(&endpoint("http://127.0.0.1:11434/v1")).expect("loopback endpoint");
        validate_model_endpoint(&endpoint("http://[::1]:11434/v1"))
            .expect("IPv6 loopback endpoint");

        for invalid in [
            "http://router.example/v1",
            "https://user:secret@router.example/v1",
            "https://router.example/v1?api-version=1",
        ] {
            assert!(
                validate_model_endpoint(&endpoint(invalid)).is_err(),
                "{invalid}"
            );
        }

        // Transport-owned names are refused whatever the value source.
        for value in [literal("secret"), credential("cred_1")] {
            let mut reserved = endpoint("https://router.example/v1");
            reserved.headers.insert("authorization".to_owned(), value);
            assert!(matches!(
                validate_model_endpoint(&reserved),
                Err(CredentialRegistryError::InvalidInput { .. })
            ));
        }
    }

    #[test]
    fn model_endpoint_headers_take_no_vault() {
        let mut in_vault = endpoint("https://router.example/v1");
        in_vault.headers.insert(
            "x-api-key".to_owned(),
            RequestHeaderValue::Credential {
                credential_id: CredentialId::new("cred_1"),
                vault_id: Some(uuid::Uuid::from_u128(1)),
            },
        );
        assert!(matches!(
            validate_model_endpoint(&in_vault),
            Err(CredentialRegistryError::InvalidInput { .. })
        ));
    }

    #[test]
    fn secret_bearing_header_names_accept_only_a_credential() {
        for name in ["api-key", "x-api-key", "proxy-authorization"] {
            let mut plain = endpoint("https://router.example/v1");
            plain.headers.insert(name.to_owned(), literal("sk-plain"));
            assert!(
                matches!(
                    validate_model_endpoint(&plain),
                    Err(CredentialRegistryError::InvalidInput { .. })
                ),
                "{name} must not accept a literal"
            );

            let mut referenced = endpoint("https://router.example/v1");
            referenced
                .headers
                .insert(name.to_owned(), credential("cred_1"));
            validate_model_endpoint(&referenced)
                .unwrap_or_else(|error| panic!("{name} accepts a credential: {error}"));
        }

        // Any other name takes either source.
        let mut other = endpoint("https://router.example/v1");
        other
            .headers
            .insert("x-tenant-token".to_owned(), credential("cred_1"));
        validate_model_endpoint(&other).expect("credential under an ordinary name");
    }

    #[test]
    fn header_names_are_lowercase_and_normalize() {
        assert_eq!(
            MODEL_ENDPOINT_HEADER_POLICY
                .normalize_name("X-Api-Key")
                .expect("valid"),
            "x-api-key"
        );
        // The endpoint's own reserved names, in any spelling.
        for reserved in [
            "Authorization",
            "Content-Type",
            "Host",
            "Cookie",
            "Set-Cookie",
        ] {
            assert!(
                matches!(
                    MODEL_ENDPOINT_HEADER_POLICY.normalize_name(reserved),
                    Err(RequestHeaderError::Reserved { .. })
                ),
                "{reserved}"
            );
        }
        // MCP protocol headers mean nothing to a model endpoint.
        assert!(
            MODEL_ENDPOINT_HEADER_POLICY
                .normalize_name("Mcp-Session-Id")
                .is_ok()
        );

        let mut mixed_case = endpoint("https://router.example/v1");
        mixed_case
            .headers
            .insert("X-Title".to_owned(), literal("Lightspeed"));
        assert!(matches!(
            validate_model_endpoint(&mixed_case),
            Err(CredentialRegistryError::InvalidInput { .. })
        ));
    }

    #[test]
    fn headers_reject_invalid_literal_values_and_excess_entries() {
        let mut invalid = endpoint("https://router.example/v1");
        invalid
            .headers
            .insert("x-tenant".to_owned(), literal("line\nbreak"));
        assert!(validate_model_endpoint(&invalid).is_err());

        let mut long = endpoint("https://router.example/v1");
        long.headers.insert(
            "x-tenant".to_owned(),
            literal(&"v".repeat(REQUEST_HEADER_VALUE_MAX_LEN + 1)),
        );
        assert!(validate_model_endpoint(&long).is_err());

        let mut crowded = endpoint("https://router.example/v1");
        crowded.headers.clear();
        for index in 0..=REQUEST_HEADERS_MAX {
            crowded
                .headers
                .insert(format!("x-header-{index}"), literal("v"));
        }
        assert!(validate_model_endpoint(&crowded).is_err());
    }

    #[test]
    fn header_values_round_trip_through_tagged_json() {
        let mut config = endpoint("https://router.example/v1");
        config
            .headers
            .insert("x-api-key".to_owned(), credential("cred_1"));

        let json = serde_json::to_value(&config).expect("encode endpoint");
        assert_eq!(
            json["headers"]["x-title"],
            serde_json::json!({ "type": "literal", "value": "Lightspeed" })
        );
        assert_eq!(
            json["headers"]["x-api-key"],
            serde_json::json!({ "type": "credential", "credential_id": "cred_1" })
        );
        assert_eq!(
            serde_json::from_value::<ModelEndpointConfig>(json).expect("decode endpoint"),
            config
        );
    }

    #[test]
    fn model_endpoint_accessors_reach_every_model_kind() {
        let endpoint = endpoint("https://router.example/v1");
        let mut configs = [
            CredentialProviderConfig::ModelApiKey(ModelApiKeyConfig {
                endpoint: Some(endpoint.clone()),
            }),
            CredentialProviderConfig::ModelOAuth(ModelOAuthConfig {
                credential_id: CredentialId::new("cred_1"),
                audience: None,
                endpoint: Some(endpoint.clone()),
            }),
            CredentialProviderConfig::ModelEndpoint(ModelEndpointOnlyConfig {
                endpoint: endpoint.clone(),
            }),
        ];
        for config in &mut configs {
            assert_eq!(config.model_endpoint(), Some(&endpoint));
            config
                .model_endpoint_mut()
                .expect("endpoint")
                .headers
                .clear();
            assert!(
                config
                    .model_endpoint()
                    .expect("endpoint")
                    .headers
                    .is_empty()
            );
        }
        assert_eq!(github_config().model_endpoint(), None);
        assert_eq!(
            CredentialProviderConfig::ModelApiKey(ModelApiKeyConfig::default()).model_endpoint(),
            None
        );
    }

    #[test]
    fn endpoints_declare_any_kind_that_can_be_called() {
        let mut models = endpoint("http://localhost:9000/v1");
        models.api_kinds = [
            "openai:audio-transcriptions",
            "openai:decisions",
            "openai:images",
            "openrouter:decisions",
            "openrouter:images",
        ]
        .map(str::to_owned)
        .to_vec();
        validate_model_endpoint(&models).expect("each kind alone or with others");
        models.api_kinds = vec!["openai:embeddings".to_owned()];
        assert!(validate_model_endpoint(&models).is_err());
    }

    #[test]
    fn credentialless_model_endpoint_validates_and_round_trips() {
        let config = CredentialProviderConfig::ModelEndpoint(ModelEndpointOnlyConfig {
            endpoint: endpoint("http://localhost:11434/v1"),
        });
        let record = CreateCredentialProviderRecord {
            provider_id: CredentialProviderId::new("model:ollama"),
            display_name: Some("Local Ollama".to_owned()),
            config: config.clone(),
            credential_secret: None,
            status: CredentialProviderStatus::Active,
            bindable: None,
            created_at_ms: 10,
        }
        .into_record();
        record.validate().expect("credentialless endpoint");
        assert_eq!(
            CredentialProviderConfig::from_json(&config.to_json().expect("encode"))
                .expect("decode"),
            config
        );
    }
}
