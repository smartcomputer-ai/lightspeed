//! Generic credential registry contracts: grants, secrets, and the token broker.
//!
//! This crate owns provider-independent control-plane models and store traits
//! for the credential substrate. Concrete persistence adapters, such as
//! `store-pg`, implement these traits outside this crate; OAuth and provider
//! drivers arrive in later milestones. Secret values only ever cross these
//! boundaries wrapped in [`SecretValue`], whose `Debug` output is redacted.

use harness::{StringIdError, validate_general_string_id};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use std::fmt;
use std::str::FromStr;
use thiserror::Error;

macro_rules! credential_string_id {
    ($name:ident) => {
        #[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(String);

        impl $name {
            pub fn new(value: impl Into<String>) -> Self {
                let value = value.into();
                Self::try_new(value)
                    .unwrap_or_else(|error| panic!("invalid {}: {error}", stringify!($name)))
            }

            pub fn try_new(value: impl Into<String>) -> Result<Self, StringIdError> {
                let value = value.into();
                validate_general_string_id(stringify!($name), &value)?;
                Ok(Self(value))
            }

            pub fn parse(value: impl Into<String>) -> Result<Self, StringIdError> {
                Self::try_new(value)
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl TryFrom<String> for $name {
            type Error = StringIdError;

            fn try_from(value: String) -> Result<Self, Self::Error> {
                Self::try_new(value)
            }
        }

        impl TryFrom<&str> for $name {
            type Error = StringIdError;

            fn try_from(value: &str) -> Result<Self, Self::Error> {
                Self::try_new(value)
            }
        }

        impl FromStr for $name {
            type Err = StringIdError;

            fn from_str(value: &str) -> Result<Self, Self::Err> {
                Self::try_new(value)
            }
        }

        impl Serialize for $name {
            fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
            where
                S: Serializer,
            {
                serializer.serialize_str(&self.0)
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
            where
                D: Deserializer<'de>,
            {
                let value = String::deserialize(deserializer)?;
                Self::try_new(value).map_err(de::Error::custom)
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }
    };
}

credential_string_id!(CredentialGrantId);
credential_string_id!(SecretId);
credential_string_id!(OAuthClientId);
credential_string_id!(CredentialFlowId);
credential_string_id!(CredentialProviderId);

mod broker;
mod flow;
mod github;
mod grants;
mod headers;
mod locks;
mod mcp_oauth;
mod memory;
mod oauth;
mod providers;
mod safe_http;
mod secrets;

pub use broker::{
    CredentialBrokerError, CredentialTokenBroker, DEFAULT_REFRESH_EXPIRY_MARGIN_MS,
    GrantTokenSource, OAuthRefreshRuntime, RegistryTokenBroker, TokenAudience, audience_covers,
};
pub use flow::{
    CredentialCallback, DEFAULT_CREDENTIAL_FLOW_TTL_MS, OAuthFlowService, StartCredentialFlow,
    StartedCredentialFlow,
};
pub use github::{
    DEFAULT_GITHUB_API_BASE_URL, GitHubApiClient, GitHubAppError, GitHubAppRuntime,
    GitHubInstallation, GitHubInstallationGrantMetadata, GitHubInstallationToken,
    HttpGitHubApiClient, SECRET_KIND_GITHUB_APP_PRIVATE_KEY, sign_github_app_jwt,
    validate_github_app_private_key,
};
pub use grants::{
    CreateCredentialGrantRecord, CredentialGrantExposure, CredentialGrantRecord,
    CredentialGrantStatus, CredentialGrantStore, CredentialGrantTokenRefresh,
    CredentialProviderKind, ListCredentialGrants, TokenCredentialUpdate,
};
pub use headers::{
    CredentialHeaderError, HeaderCredentialError, REQUEST_HEADER_NAME_MAX_LEN,
    REQUEST_HEADER_VALUE_MAX_LEN, REQUEST_HEADERS_MAX, RequestHeaderError, RequestHeaderPolicy,
    RequestHeaderValue, RequestHeaders, credential_header_value, resolve_credential_header,
};
pub use locks::{GrantLockGuard, GrantRefreshLock, InMemoryGrantLocks};
pub use mcp_oauth::{
    CimdConfig, HttpOAuthMetadataClient, McpOAuthChallenge, McpOAuthDriver, McpOAuthError,
    McpOAuthTarget, McpOAuthTokenContext, OAuthMetadataClient, ProtectedResourceMetadata,
    mcp_oauth_client_id, parse_mcp_oauth_challenge,
};
pub use memory::{
    InMemoryCredentialFlowStore, InMemoryCredentialGrantStore, InMemoryCredentialProviderStore,
    InMemoryOAuthClientStore, InMemorySecretStore,
};
pub use oauth::{
    CreateCredentialFlowRecord, CreateOAuthClientRecord, CredentialFlowRecord,
    CredentialFlowStatus, CredentialFlowStore, FinishCredentialFlow, HttpOAuthTokenClient,
    OAuthClientRecord, OAuthClientStore, OAuthTokenClient, OAuthTokenError, OAuthTokenGrant,
    OAuthTokenRequest, OAuthTokenResponse, SECRET_KIND_OAUTH_ACCESS_TOKEN,
    SECRET_KIND_OAUTH_CLIENT_SECRET, SECRET_KIND_OAUTH_PKCE_VERIFIER,
    SECRET_KIND_OAUTH_REFRESH_TOKEN, TokenEndpointAuthMethod, build_authorization_url,
    generate_pkce_verifier, generate_state, pkce_challenge_s256, state_hash,
};
pub use providers::{
    CreateCredentialProviderRecord, CredentialProviderConfig, CredentialProviderRecord,
    CredentialProviderStatus, CredentialProviderStore, GitHubAppConfig,
    MODEL_ENDPOINT_HEADER_POLICY, ModelApiKeyConfig, ModelEndpointConfig, ModelEndpointOnlyConfig,
    ModelOAuthConfig, model_api_key_not_set_message, model_auth_provider_id,
};
pub use safe_http::{
    DEFAULT_OAUTH_HTTP_MAX_BODY_BYTES, DEFAULT_OAUTH_HTTP_MAX_HEADER_BYTES,
    DEFAULT_OAUTH_HTTP_MAX_REDIRECTS, InvalidPrivateNetwork, PinnedHttpError, PinnedHttpPolicy,
    PrivateNetworkAccess, PrivateNetworkList, is_public_network_ip,
};
pub use secrets::{
    PutSecretRecord, SECRET_KIND_MODEL_API_KEY, SECRET_KIND_STATIC_TOKEN, SecretRecordMeta,
    SecretStore, SecretValue, generate_prefixed_secret, is_prefixed_secret, secret_display_prefix,
    secret_sha256_hex,
};
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum CredentialRegistryError {
    #[error("credential grant already exists: {grant_id}")]
    GrantAlreadyExists { grant_id: CredentialGrantId },

    #[error("credential grant not found: {grant_id}")]
    GrantNotFound { grant_id: CredentialGrantId },

    #[error("secret already exists: {secret_id}")]
    SecretAlreadyExists { secret_id: SecretId },

    #[error("secret not found: {secret_id}")]
    SecretNotFound { secret_id: SecretId },

    #[error("oauth client already exists: {client_id}")]
    ClientAlreadyExists { client_id: OAuthClientId },

    #[error("oauth client not found: {client_id}")]
    ClientNotFound { client_id: OAuthClientId },

    #[error("credential provider already exists: {provider_id}")]
    ProviderAlreadyExists { provider_id: CredentialProviderId },

    #[error("credential provider not found: {provider_id}")]
    ProviderNotFound { provider_id: CredentialProviderId },

    #[error("credential flow already exists: {flow_id}")]
    FlowAlreadyExists { flow_id: CredentialFlowId },

    #[error("credential flow not found: {flow_id}")]
    FlowNotFound { flow_id: CredentialFlowId },

    #[error("credential flow was already consumed: {flow_id}")]
    FlowAlreadyConsumed { flow_id: CredentialFlowId },

    #[error("credential flow was already completed: {flow_id}")]
    FlowAlreadyCompleted { flow_id: CredentialFlowId },

    #[error("credential flow is expired: {flow_id}")]
    FlowExpired { flow_id: CredentialFlowId },

    #[error("authorization callback state is unknown or no longer valid")]
    UnknownCallbackState,

    #[error("invalid credential registry request: {message}")]
    InvalidInput { message: String },

    #[error("credential registry store failure: {message}")]
    Store { message: String },
}

/// Generate a random id with the given prefix: `prefix` + 32 lowercase hex
/// characters from the OS RNG (128 bits).
pub fn random_credential_id(prefix: &str) -> String {
    use rand::TryRng;

    let mut bytes = [0u8; 16];
    rand::rngs::SysRng
        .try_fill_bytes(&mut bytes)
        .expect("OS random source unavailable");
    format!("{prefix}{}", hex::encode(bytes))
}

const CREDENTIAL_URL_MAX_LEN: usize = 2048;
const CREDENTIAL_COMPONENT_MAX_LEN: usize = 128;

pub(crate) fn validate_nonempty_string(
    name: &'static str,
    value: &str,
) -> Result<(), CredentialRegistryError> {
    if value.is_empty() {
        return Err(CredentialRegistryError::InvalidInput {
            message: format!("{name} must not be empty"),
        });
    }
    Ok(())
}

pub(crate) fn validate_nonempty_optional(
    name: &'static str,
    value: Option<&str>,
) -> Result<(), CredentialRegistryError> {
    if let Some(value) = value {
        validate_nonempty_string(name, value)?;
    }
    Ok(())
}

pub(crate) fn validate_nonnegative_i64(
    value: i64,
    name: &'static str,
) -> Result<(), CredentialRegistryError> {
    if value < 0 {
        return Err(CredentialRegistryError::InvalidInput {
            message: format!("{name} must be nonnegative: {value}"),
        });
    }
    Ok(())
}

pub(crate) fn validate_token_component(
    name: &'static str,
    value: &str,
) -> Result<(), CredentialRegistryError> {
    validate_nonempty_string(name, value)?;
    if value.len() > CREDENTIAL_COMPONENT_MAX_LEN {
        return Err(CredentialRegistryError::InvalidInput {
            message: format!(
                "{name} is too long: {} bytes, max {}",
                value.len(),
                CREDENTIAL_COMPONENT_MAX_LEN
            ),
        });
    }
    if value.chars().any(char::is_whitespace) || value.chars().any(|ch| ch.is_control()) {
        return Err(CredentialRegistryError::InvalidInput {
            message: format!("{name} must not contain whitespace or control characters"),
        });
    }
    Ok(())
}

/// Validate an audience/resource identifier: an absolute http(s) URL without
/// credentials, fragments, whitespace, or control characters.
pub(crate) fn validate_audience_url(value: &str) -> Result<(), CredentialRegistryError> {
    if value.is_empty() {
        return Err(CredentialRegistryError::InvalidInput {
            message: "audience URL must not be empty".to_owned(),
        });
    }
    if value.len() > CREDENTIAL_URL_MAX_LEN {
        return Err(CredentialRegistryError::InvalidInput {
            message: format!(
                "audience URL is too long: {} bytes, max {}",
                value.len(),
                CREDENTIAL_URL_MAX_LEN
            ),
        });
    }
    if value.chars().any(char::is_whitespace) || value.chars().any(|ch| ch.is_control()) {
        return Err(CredentialRegistryError::InvalidInput {
            message: "audience URL must not contain whitespace or control characters".to_owned(),
        });
    }
    if value.contains('#') {
        return Err(CredentialRegistryError::InvalidInput {
            message: "audience URL must not contain a fragment".to_owned(),
        });
    }
    let Some((scheme, rest)) = value.split_once("://") else {
        return Err(CredentialRegistryError::InvalidInput {
            message: "audience URL must include http:// or https:// scheme".to_owned(),
        });
    };
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return Err(CredentialRegistryError::InvalidInput {
            message: format!("audience URL scheme {scheme:?} is not supported"),
        });
    }
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if authority.is_empty() {
        return Err(CredentialRegistryError::InvalidInput {
            message: "audience URL host must not be empty".to_owned(),
        });
    }
    if authority.contains('@') {
        return Err(CredentialRegistryError::InvalidInput {
            message: "audience URL must not include credentials".to_owned(),
        });
    }
    Ok(())
}

/// Validate an OAuth authorization/token endpoint URL: an absolute URL that
/// passes [`validate_audience_url`] and uses `https`, except for loopback
/// hosts where plain `http` is allowed for local development and tests.
pub(crate) fn validate_oauth_endpoint_url(
    name: &'static str,
    value: &str,
) -> Result<(), CredentialRegistryError> {
    validate_audience_url(value).map_err(|error| match error {
        CredentialRegistryError::InvalidInput { message } => {
            CredentialRegistryError::InvalidInput {
                message: format!("{name}: {message}"),
            }
        }
        other => other,
    })?;
    let Some((scheme, rest)) = value.split_once("://") else {
        return Err(CredentialRegistryError::InvalidInput {
            message: format!("{name} must include a scheme"),
        });
    };
    if scheme.eq_ignore_ascii_case("https") {
        return Ok(());
    }
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let host =
        rest[..authority_end]
            .rsplit_once(':')
            .map_or(&rest[..authority_end], |(host, port)| {
                if port.chars().all(|ch| ch.is_ascii_digit()) {
                    host
                } else {
                    &rest[..authority_end]
                }
            });
    let loopback =
        host.eq_ignore_ascii_case("localhost") || host.starts_with("127.") || host == "[::1]";
    if loopback {
        return Ok(());
    }
    Err(CredentialRegistryError::InvalidInput {
        message: format!("{name} must use https (http is allowed only for loopback hosts)"),
    })
}

pub(crate) fn validate_scopes(values: &[String]) -> Result<(), CredentialRegistryError> {
    let mut seen = std::collections::BTreeSet::new();
    for value in values {
        validate_token_component("scope", value)?;
        if !seen.insert(value.as_str()) {
            return Err(CredentialRegistryError::InvalidInput {
                message: format!("duplicate scope {value}"),
            });
        }
    }
    Ok(())
}
