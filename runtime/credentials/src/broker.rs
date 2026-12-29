use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use thiserror::Error;

use crate::{
    CredentialId, CredentialProviderKind, CredentialRecord, CredentialRefreshLock,
    CredentialRegistryError, CredentialStatus, CredentialStore, CredentialTokenRefresh,
    McpOAuthTokenContext, OAuthClientStore, OAuthTokenClient, OAuthTokenError, OAuthTokenGrant,
    OAuthTokenRequest, PutSecretRecord, SECRET_KIND_OAUTH_ACCESS_TOKEN,
    SECRET_KIND_OAUTH_REFRESH_TOKEN, SecretId, SecretStore, SecretValue, random_credential_id,
};

/// The resource a resolved token is about to be sent to. Audience enforcement
/// is the broker's job: a credential bound to an audience only resolves for
/// resources that audience covers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TokenAudience {
    /// Canonical remote MCP server resource URL (RFC 8707 resource).
    McpResource(String),
    /// GitHub REST API base URL the installation token is for.
    GitHubApi(String),
    /// Model provider API base URL an LLM/model call is about to hit
    /// for model-provider OAuth. Bindings without a configured audience
    /// request a non-URL `model:<provider_id>` sentinel, which only
    /// audience-unrestricted credentials cover.
    ModelProvider(String),
    /// Resource asserted by a trusted service requesting a retrievable-credential
    /// lease. Provider-specific callers still use the variants above.
    ServiceLease(String),
}

impl TokenAudience {
    fn resource(&self) -> &str {
        match self {
            Self::McpResource(resource) => resource,
            Self::GitHubApi(resource) => resource,
            Self::ModelProvider(resource) => resource,
            Self::ServiceLease(resource) => resource,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum CredentialBrokerError {
    #[error("credential not found: {credential_id}")]
    CredentialNotFound { credential_id: CredentialId },

    #[error("credential {credential_id} is not active: {status:?}")]
    CredentialNotActive {
        credential_id: CredentialId,
        status: CredentialStatus,
    },

    #[error("credential {credential_id} is expired")]
    CredentialExpired { credential_id: CredentialId },

    #[error("credential {credential_id} does not cover audience {requested}")]
    AudienceMismatch {
        credential_id: CredentialId,
        requested: String,
    },

    /// A token credential declared without its value, which is set later.
    #[error(
        "credential {credential_id} has no value yet; set it under Credentials or with lightspeed credential replace"
    )]
    ValueNotSet { credential_id: CredentialId },

    /// The credential names a stored token that cannot be read.
    #[error("credential {credential_id} has no resolvable token secret")]
    SecretMissing { credential_id: CredentialId },

    #[error("credential {credential_id} token refresh failed: {message}")]
    RefreshFailed {
        credential_id: CredentialId,
        message: String,
        /// The token endpoint did not answer or was overloaded, so a later
        /// attempt can succeed.
        temporary: bool,
    },

    #[error("credential {credential_id} token mint failed: {message}")]
    MintFailed {
        credential_id: CredentialId,
        message: String,
        /// GitHub did not answer or was overloaded, so a later attempt can
        /// succeed.
        temporary: bool,
    },

    #[error(
        "no token source is configured for provider kind {provider_kind:?} (credential {credential_id})"
    )]
    SourceNotConfigured {
        credential_id: CredentialId,
        provider_kind: CredentialProviderKind,
    },

    #[error("auth broker store failure: {message}")]
    Store { message: String },
}

impl CredentialBrokerError {
    /// Whether the same request can succeed a moment later, without anyone
    /// changing the credential.
    pub fn is_temporary(&self) -> bool {
        match self {
            Self::RefreshFailed { temporary, .. } | Self::MintFailed { temporary, .. } => {
                *temporary
            }
            Self::Store { .. } => true,
            Self::CredentialNotFound { .. }
            | Self::CredentialNotActive { .. }
            | Self::CredentialExpired { .. }
            | Self::AudienceMismatch { .. }
            | Self::ValueNotSet { .. }
            | Self::SecretMissing { .. }
            | Self::SourceNotConfigured { .. } => false,
        }
    }
}

/// Whether an HTTP request failed only for now: no answer at all, or one
/// that asks to come back later.
pub(crate) fn http_failure_is_temporary(status: Option<u16>) -> bool {
    status.is_none_or(|status| matches!(status, 408 | 429 | 500..=599))
}

#[async_trait]
pub trait CredentialTokenBroker: Send + Sync {
    /// Resolve a current bearer token for `credential_id`, enforcing credential status,
    /// expiry, and audience, renewing (refreshing/minting) when needed. Fails
    /// with a typed error; never returns a silent absence. Whether a credential
    /// may be absent is decided from the server record before the broker is asked.
    async fn bearer_token(
        &self,
        credential_id: &CredentialId,
        audience: &TokenAudience,
    ) -> Result<SecretValue, CredentialBrokerError>;
}

/// Provider-kind-specific token resolution behind the generic broker. The
/// broker owns credential loading, status/audience enforcement, and per-credential
/// single-flight locking; sources own how a token is obtained for their
/// provider kind (stored secret, OAuth refresh, on-demand mint, ...).
#[async_trait]
pub trait CredentialTokenSource: Send + Sync {
    /// Fast path, called without the per-credential lock: return a token that is
    /// currently valid (outside any expiry margin), `None` when renewal is
    /// needed, or a typed error when the credential cannot resolve at all.
    async fn current_token(
        &self,
        credential: &CredentialRecord,
        now_ms: i64,
    ) -> Result<Option<SecretValue>, CredentialBrokerError>;

    /// Slow path, called with the per-credential lock held after the credential was
    /// re-read and `current_token` re-checked. Implementations own their
    /// provider-specific credential-status transitions (`NeedsReauth`, `Failed`).
    async fn renew_token(
        &self,
        credential: &CredentialRecord,
        now_ms: i64,
    ) -> Result<SecretValue, CredentialBrokerError>;
}

/// Returns true when `audience` covers `resource`: exact match, or a
/// path-boundary prefix match. Comparison is byte-wise; audiences and
/// resources are validated, normalized URLs.
pub fn audience_covers(audience: &str, resource: &str) -> bool {
    if audience == resource {
        return true;
    }
    if let Some(rest) = resource.strip_prefix(audience) {
        return audience.ends_with('/') || rest.starts_with('/') || rest.starts_with('?');
    }
    false
}

/// Renew tokens this close to (or past) `expires_at_ms` instead of using
/// the stored or cached token, so a token does not expire mid provider call.
pub const DEFAULT_REFRESH_EXPIRY_MARGIN_MS: i64 = 60_000;

/// OAuth refresh dependencies for [`RegistryTokenBroker`]. Without this
/// configuration the broker resolves stored tokens only and OAuth credentials
/// expire instead of refreshing.
#[derive(Clone)]
pub struct OAuthRefreshRuntime {
    pub clients: Arc<dyn OAuthClientStore>,
    pub token_client: Arc<dyn OAuthTokenClient>,
    pub expiry_margin_ms: i64,
}

impl OAuthRefreshRuntime {
    pub fn new(
        clients: Arc<dyn OAuthClientStore>,
        token_client: Arc<dyn OAuthTokenClient>,
    ) -> Self {
        Self {
            clients,
            token_client,
            expiry_margin_ms: DEFAULT_REFRESH_EXPIRY_MARGIN_MS,
        }
    }

    pub fn with_expiry_margin_ms(mut self, expiry_margin_ms: i64) -> Self {
        self.expiry_margin_ms = expiry_margin_ms.max(0);
        self
    }
}

/// Provider kinds whose credentials carry a stored access token (optionally
/// refreshable through OAuth). Served by [`StoredTokenSource`].
const STORED_TOKEN_KINDS: [CredentialProviderKind; 3] = [
    CredentialProviderKind::StaticToken,
    CredentialProviderKind::McpOAuth,
    CredentialProviderKind::CustomOAuth,
];

/// Token source for credentials with stored access tokens: static bearer imports
/// and OAuth credentials. With an [`OAuthRefreshRuntime`] configured, expiring
/// OAuth tokens refresh (with rotation persisted atomically); without one,
/// stored tokens are served until they expire.
struct StoredTokenSource {
    credentials: Arc<dyn CredentialStore>,
    secrets: Arc<dyn SecretStore>,
    refresh: Option<OAuthRefreshRuntime>,
}

impl StoredTokenSource {
    async fn read_access_token(
        &self,
        credential: &CredentialRecord,
    ) -> Result<SecretValue, CredentialBrokerError> {
        let Some(secret_id) = &credential.access_token_secret else {
            // A token credential may be declared before its value is set;
            // an OAuth credential always holds the token of its token set.
            return Err(
                if credential.provider_kind == CredentialProviderKind::StaticToken {
                    CredentialBrokerError::ValueNotSet {
                        credential_id: credential.credential_id.clone(),
                    }
                } else {
                    CredentialBrokerError::SecretMissing {
                        credential_id: credential.credential_id.clone(),
                    }
                },
            );
        };
        let (_, value) =
            self.secrets
                .read_secret(secret_id)
                .await
                .map_err(|error| match error {
                    CredentialRegistryError::SecretNotFound { .. } => {
                        CredentialBrokerError::SecretMissing {
                            credential_id: credential.credential_id.clone(),
                        }
                    }
                    other => CredentialBrokerError::Store {
                        message: other.to_string(),
                    },
                })?;
        Ok(value)
    }

    /// The stored access token can be served as-is: it exists and is not
    /// inside the refresh margin.
    fn token_is_fresh(credential: &CredentialRecord, now_ms: i64, margin_ms: i64) -> bool {
        credential.access_token_secret.is_some()
            && credential
                .expires_at_ms
                .is_none_or(|expires_at_ms| now_ms < expires_at_ms.saturating_sub(margin_ms))
    }

    fn token_is_usable(credential: &CredentialRecord, now_ms: i64) -> bool {
        credential.access_token_secret.is_some()
            && credential
                .expires_at_ms
                .is_none_or(|expires_at_ms| now_ms < expires_at_ms)
    }

    fn refresh_available(&self, credential: &CredentialRecord) -> bool {
        self.refresh.is_some()
            && credential.refresh_token_secret.is_some()
            && credential.oauth_client.is_some()
    }

    /// Refresh the credential's tokens. Caller holds the per-credential lock and has
    /// re-checked freshness. Returns the new access token.
    async fn refresh_credential(
        &self,
        credential: &CredentialRecord,
        oauth: &OAuthRefreshRuntime,
        now_ms: i64,
    ) -> Result<SecretValue, CredentialBrokerError> {
        let credential_id = credential.credential_id.clone();
        let store_error = |message: String| CredentialBrokerError::Store { message };
        let refresh_error = |message: String| CredentialBrokerError::RefreshFailed {
            credential_id: credential_id.clone(),
            message,
            temporary: false,
        };

        let client_id = credential
            .oauth_client
            .as_ref()
            .ok_or_else(|| refresh_error("credential has no oauth client reference".to_owned()))?;
        let client = oauth
            .clients
            .read_oauth_client(client_id)
            .await
            .map_err(|error| refresh_error(format!("load oauth client: {error}")))?;
        let refresh_secret_id = credential
            .refresh_token_secret
            .clone()
            .ok_or_else(|| refresh_error("credential has no refresh token".to_owned()))?;
        let (_, refresh_token) = self
            .secrets
            .read_secret(&refresh_secret_id)
            .await
            .map_err(|error| store_error(format!("read refresh token: {error}")))?;
        let client_secret = match &client.client_secret {
            Some(secret_id) => Some(
                self.secrets
                    .read_secret(secret_id)
                    .await
                    .map_err(|error| store_error(format!("read client secret: {error}")))?
                    .1,
            ),
            None => None,
        };

        let request = OAuthTokenRequest {
            token_endpoint: client.token_endpoint.clone(),
            remote_client_id: client.remote_client_id.clone(),
            client_secret,
            auth_method: client.token_endpoint_auth_method,
            grant: OAuthTokenGrant::RefreshToken { refresh_token },
            resource: credential.audience.clone(),
            mcp: (credential.provider_kind == CredentialProviderKind::McpOAuth).then(|| {
                McpOAuthTokenContext {
                    authorization_endpoint: client.authorization_endpoint.clone(),
                    issuer: client.authorization_server_issuer.clone(),
                    require_issuer: client.authorization_response_iss_parameter_supported,
                    scopes_supported: client.authorization_server_scopes_supported.clone(),
                    requested_scopes: credential.scopes.clone(),
                }
            }),
        };
        let response = match oauth.token_client.request_token(&request).await {
            Ok(response) => response,
            Err(OAuthTokenError::InvalidGrant { .. }) => {
                // The refresh token is dead; further attempts cannot succeed
                // until the user reauthorizes.
                let _ = self
                    .credentials
                    .update_credential_status(&credential_id, CredentialStatus::NeedsReauth, now_ms)
                    .await;
                return Err(CredentialBrokerError::CredentialNotActive {
                    credential_id: credential_id.clone(),
                    status: CredentialStatus::NeedsReauth,
                });
            }
            Err(error) => {
                return Err(CredentialBrokerError::RefreshFailed {
                    credential_id: credential_id.clone(),
                    message: error.to_string(),
                    temporary: match &error {
                        OAuthTokenError::Http { status, .. } => http_failure_is_temporary(*status),
                        // The OAuth codes that stand for 503 and 500.
                        OAuthTokenError::Protocol { error, .. } => {
                            matches!(error.as_str(), "temporarily_unavailable" | "server_error")
                        }
                        _ => false,
                    },
                });
            }
        };
        if !response.token_type.eq_ignore_ascii_case("bearer") {
            return Err(refresh_error(format!(
                "unsupported token_type {:?}",
                response.token_type
            )));
        }

        // Persist the rotated refresh token first: once the AS rotated it,
        // losing the new value strands the credential.
        let new_refresh_secret_id = match &response.refresh_token {
            Some(refresh_token) => {
                let secret_id = random_secret_id()?;
                self.secrets
                    .put_secret(PutSecretRecord {
                        secret_id: secret_id.clone(),
                        secret_kind: SECRET_KIND_OAUTH_REFRESH_TOKEN.to_owned(),
                        value: refresh_token.clone(),
                        created_at_ms: now_ms,
                    })
                    .await
                    .map_err(|error| {
                        store_error(format!("store rotated refresh token: {error}"))
                    })?;
                Some(secret_id)
            }
            None => None,
        };
        let new_access_secret_id = random_secret_id()?;
        self.secrets
            .put_secret(PutSecretRecord {
                secret_id: new_access_secret_id.clone(),
                secret_kind: SECRET_KIND_OAUTH_ACCESS_TOKEN.to_owned(),
                value: response.access_token.clone(),
                created_at_ms: now_ms,
            })
            .await
            .map_err(|error| store_error(format!("store refreshed access token: {error}")))?;

        let old_access_secret = credential.access_token_secret.clone();
        let old_refresh_secret = credential.refresh_token_secret.clone();
        self.credentials
            .record_credential_refresh(
                &credential_id,
                CredentialTokenRefresh {
                    access_token_secret: new_access_secret_id,
                    refresh_token_secret: new_refresh_secret_id.clone(),
                    expires_at_ms: response
                        .expires_in_secs
                        .map(|secs| now_ms.saturating_add(secs.saturating_mul(1000))),
                    updated_at_ms: now_ms,
                },
            )
            .await
            .map_err(|error| store_error(format!("record credential refresh: {error}")))?;

        // The credential row now points at the new secrets; the old ones are
        // unreachable and removed best-effort.
        if let Some(old_access_secret) = old_access_secret {
            let _ = self.secrets.delete_secret(&old_access_secret).await;
        }
        if new_refresh_secret_id.is_some()
            && let Some(old_refresh_secret) = old_refresh_secret
        {
            let _ = self.secrets.delete_secret(&old_refresh_secret).await;
        }
        Ok(response.access_token)
    }
}

#[async_trait]
impl CredentialTokenSource for StoredTokenSource {
    async fn current_token(
        &self,
        credential: &CredentialRecord,
        now_ms: i64,
    ) -> Result<Option<SecretValue>, CredentialBrokerError> {
        let margin_ms = self
            .refresh
            .as_ref()
            .map_or(0, |refresh| refresh.expiry_margin_ms);
        if Self::token_is_fresh(credential, now_ms, margin_ms) {
            return self.read_access_token(credential).await.map(Some);
        }
        if !self.refresh_available(credential) {
            if credential
                .expires_at_ms
                .is_some_and(|expires_at_ms| now_ms >= expires_at_ms)
            {
                return Err(CredentialBrokerError::CredentialExpired {
                    credential_id: credential.credential_id.clone(),
                });
            }
            // Inside the margin without a refresh path: still valid.
            return self.read_access_token(credential).await.map(Some);
        }
        Ok(None)
    }

    async fn renew_token(
        &self,
        credential: &CredentialRecord,
        now_ms: i64,
    ) -> Result<SecretValue, CredentialBrokerError> {
        let Some(oauth) = &self.refresh else {
            // current_token only defers to renewal when refresh is available.
            return Err(CredentialBrokerError::RefreshFailed {
                credential_id: credential.credential_id.clone(),
                message: "oauth refresh is not configured".to_owned(),
                temporary: false,
            });
        };
        match self.refresh_credential(credential, oauth, now_ms).await {
            Ok(token) => Ok(token),
            Err(error @ CredentialBrokerError::CredentialNotActive { .. }) => Err(error),
            Err(error) => {
                // Inside the margin but not yet expired the stored token
                // is still valid; serve it instead of failing the call on
                // a transient refresh problem.
                if Self::token_is_usable(credential, now_ms) {
                    return self.read_access_token(credential).await;
                }
                Err(error)
            }
        }
    }
}

/// Broker over the registry store traits. Loads credentials, enforces status and
/// audience, and serializes renewal single-flight per credential; how a token is
/// obtained for each provider kind is delegated to the registered
/// [`CredentialTokenSource`]s (stored/OAuth-refreshable tokens built in, on-demand
/// minters such as the GitHub App runtime registered via
/// [`RegistryTokenBroker::with_token_source`]).
#[derive(Clone)]
pub struct RegistryTokenBroker {
    credentials: Arc<dyn CredentialStore>,
    secrets: Arc<dyn SecretStore>,
    locks: Arc<dyn CredentialRefreshLock>,
    sources: BTreeMap<CredentialProviderKind, Arc<dyn CredentialTokenSource>>,
    now_ms: Arc<dyn Fn() -> i64 + Send + Sync>,
}

impl RegistryTokenBroker {
    pub fn new(
        credentials: Arc<dyn CredentialStore>,
        secrets: Arc<dyn SecretStore>,
        locks: Arc<dyn CredentialRefreshLock>,
    ) -> Self {
        let mut broker = Self {
            credentials,
            secrets,
            locks,
            sources: BTreeMap::new(),
            now_ms: Arc::new(system_now_ms),
        };
        broker.register_stored_source(None);
        broker
    }

    pub fn with_oauth_refresh(mut self, oauth: OAuthRefreshRuntime) -> Self {
        self.register_stored_source(Some(oauth));
        self
    }

    /// Register the token source for a provider kind, replacing any existing
    /// registration for that kind.
    pub fn with_token_source(
        mut self,
        provider_kind: CredentialProviderKind,
        source: Arc<dyn CredentialTokenSource>,
    ) -> Self {
        self.sources.insert(provider_kind, source);
        self
    }

    pub fn with_now_fn(mut self, now_ms: Arc<dyn Fn() -> i64 + Send + Sync>) -> Self {
        self.now_ms = now_ms;
        self
    }

    fn register_stored_source(&mut self, refresh: Option<OAuthRefreshRuntime>) {
        let source: Arc<dyn CredentialTokenSource> = Arc::new(StoredTokenSource {
            credentials: self.credentials.clone(),
            secrets: self.secrets.clone(),
            refresh,
        });
        for kind in STORED_TOKEN_KINDS {
            self.sources.insert(kind, source.clone());
        }
    }

    async fn read_checked_credential(
        &self,
        credential_id: &CredentialId,
        audience: &TokenAudience,
    ) -> Result<CredentialRecord, CredentialBrokerError> {
        let credential = self
            .credentials
            .read_credential(credential_id)
            .await
            .map_err(|error| match error {
                CredentialRegistryError::CredentialNotFound { credential_id } => {
                    CredentialBrokerError::CredentialNotFound { credential_id }
                }
                other => CredentialBrokerError::Store {
                    message: other.to_string(),
                },
            })?;
        if credential.status != CredentialStatus::Active {
            return Err(CredentialBrokerError::CredentialNotActive {
                credential_id: credential.credential_id,
                status: credential.status,
            });
        }
        if let Some(credential_audience) = &credential.audience
            && !audience_covers(credential_audience, audience.resource())
        {
            return Err(CredentialBrokerError::AudienceMismatch {
                credential_id: credential.credential_id,
                requested: audience.resource().to_owned(),
            });
        }
        Ok(credential)
    }
}

fn random_secret_id() -> Result<SecretId, CredentialBrokerError> {
    SecretId::try_new(random_credential_id("authsec_")).map_err(|error| {
        CredentialBrokerError::Store {
            message: format!("generate secret id: {error}"),
        }
    })
}

pub(crate) fn system_now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| i64::try_from(duration.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

#[async_trait]
impl CredentialTokenBroker for RegistryTokenBroker {
    async fn bearer_token(
        &self,
        credential_id: &CredentialId,
        audience: &TokenAudience,
    ) -> Result<SecretValue, CredentialBrokerError> {
        let credential = self
            .read_checked_credential(credential_id, audience)
            .await?;
        let Some(source) = self.sources.get(&credential.provider_kind).cloned() else {
            return Err(CredentialBrokerError::SourceNotConfigured {
                credential_id: credential.credential_id,
                provider_kind: credential.provider_kind,
            });
        };

        if let Some(token) = source.current_token(&credential, (self.now_ms)()).await? {
            return Ok(token);
        }

        let _guard = self
            .locks
            .lock_credential(credential_id)
            .await
            .map_err(|error| CredentialBrokerError::Store {
                message: format!("acquire credential renewal lock: {error}"),
            })?;
        // Re-read and re-check under the lock: a concurrent resolver may
        // have renewed while this call waited.
        let credential = self
            .read_checked_credential(credential_id, audience)
            .await?;
        if let Some(token) = source.current_token(&credential, (self.now_ms)()).await? {
            return Ok(token);
        }
        source.renew_token(&credential, (self.now_ms)()).await
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicI64, Ordering};

    use super::*;
    use crate::{
        CreateCredentialRecord, CreateOAuthClientRecord, InMemoryCredentialLocks,
        InMemoryCredentialStore, InMemoryOAuthClientStore, InMemorySecretStore, OAuthClientId,
        OAuthTokenResponse, SECRET_KIND_STATIC_TOKEN, TokenEndpointAuthMethod,
    };

    fn credential_request(credential_id: &str, audience: Option<&str>) -> CreateCredentialRecord {
        CreateCredentialRecord {
            credential_id: CredentialId::new(credential_id),
            provider_id: "static".to_owned(),
            provider_kind: CredentialProviderKind::StaticToken,
            exposure: crate::CredentialExposure::Brokered,
            created_by: api::Attribution::Local,
            display_name: None,
            subject_hint: None,
            scopes: Vec::new(),
            audience: audience.map(str::to_owned),
            access_token_secret: Some(SecretId::new("authsec_1")),
            refresh_token_secret: None,
            oauth_client: None,
            expires_at_ms: None,
            status: CredentialStatus::Active,
            metadata: serde_json::Value::Object(Default::default()),
            created_at_ms: 10,
        }
    }

    async fn broker_with(
        credential: CreateCredentialRecord,
        token: Option<&str>,
    ) -> RegistryTokenBroker {
        let credentials = Arc::new(InMemoryCredentialStore::new());
        let secrets = Arc::new(InMemorySecretStore::new());
        credentials
            .create_credential(credential)
            .await
            .expect("create credential");
        if let Some(token) = token {
            secrets
                .put_secret(PutSecretRecord {
                    secret_id: SecretId::new("authsec_1"),
                    secret_kind: SECRET_KIND_STATIC_TOKEN.to_owned(),
                    value: SecretValue::new(token),
                    created_at_ms: 10,
                })
                .await
                .expect("put secret");
        }
        RegistryTokenBroker::new(
            credentials,
            secrets,
            Arc::new(InMemoryCredentialLocks::new()),
        )
    }

    fn mcp_audience(resource: &str) -> TokenAudience {
        TokenAudience::McpResource(resource.to_owned())
    }

    #[test]
    fn audience_covering_uses_path_boundaries() {
        assert!(audience_covers(
            "https://crm.example.com/mcp",
            "https://crm.example.com/mcp"
        ));
        assert!(audience_covers(
            "https://crm.example.com",
            "https://crm.example.com/mcp"
        ));
        assert!(audience_covers(
            "https://crm.example.com/mcp",
            "https://crm.example.com/mcp?tenant=1"
        ));
        assert!(!audience_covers(
            "https://crm.example.com/mcp",
            "https://crm.example.com/mcpx"
        ));
        assert!(!audience_covers(
            "https://crm.example.com",
            "https://crm.example.com.evil.com/mcp"
        ));
    }

    #[tokio::test]
    async fn broker_resolves_active_static_token_credential() {
        let broker = broker_with(
            credential_request("cred_1", Some("https://crm.example.com")),
            Some("token-123"),
        )
        .await;

        let token = broker
            .bearer_token(
                &CredentialId::new("cred_1"),
                &mcp_audience("https://crm.example.com/mcp"),
            )
            .await
            .expect("resolve token");

        assert_eq!(token.expose(), "token-123");
    }

    #[tokio::test]
    async fn broker_rejects_unknown_credential() {
        let broker = broker_with(credential_request("cred_1", None), Some("token-123")).await;

        let error = broker
            .bearer_token(
                &CredentialId::new("cred_missing"),
                &mcp_audience("https://crm.example.com/mcp"),
            )
            .await
            .expect_err("unknown credential must fail");

        assert!(matches!(
            error,
            CredentialBrokerError::CredentialNotFound { .. }
        ));
    }

    #[tokio::test]
    async fn broker_rejects_revoked_credential() {
        let broker = broker_with(credential_request("cred_1", None), Some("token-123")).await;
        broker
            .credentials
            .update_credential_status(&CredentialId::new("cred_1"), CredentialStatus::Revoked, 20)
            .await
            .expect("revoke credential");

        let error = broker
            .bearer_token(
                &CredentialId::new("cred_1"),
                &mcp_audience("https://crm.example.com/mcp"),
            )
            .await
            .expect_err("revoked credential must fail");

        assert!(matches!(
            error,
            CredentialBrokerError::CredentialNotActive {
                status: CredentialStatus::Revoked,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn broker_rejects_audience_mismatch() {
        let broker = broker_with(
            credential_request("cred_1", Some("https://crm.example.com/mcp")),
            Some("token-123"),
        )
        .await;

        let error = broker
            .bearer_token(
                &CredentialId::new("cred_1"),
                &mcp_audience("https://other.example.com/mcp"),
            )
            .await
            .expect_err("audience mismatch must fail");

        assert!(matches!(
            error,
            CredentialBrokerError::AudienceMismatch { .. }
        ));
    }

    #[tokio::test]
    async fn broker_rejects_expired_credential_without_refresh_path() {
        let mut request = credential_request("cred_1", None);
        request.expires_at_ms = Some(100);
        let broker = broker_with(request, Some("token-123"))
            .await
            .with_now_fn(Arc::new(|| 200));

        let error = broker
            .bearer_token(
                &CredentialId::new("cred_1"),
                &mcp_audience("https://crm.example.com/mcp"),
            )
            .await
            .expect_err("expired credential must fail");

        assert!(matches!(
            error,
            CredentialBrokerError::CredentialExpired { .. }
        ));
    }

    #[tokio::test]
    async fn broker_reports_missing_secret() {
        let broker = broker_with(credential_request("cred_1", None), None).await;

        let error = broker
            .bearer_token(
                &CredentialId::new("cred_1"),
                &mcp_audience("https://crm.example.com/mcp"),
            )
            .await
            .expect_err("missing secret must fail");

        assert!(matches!(error, CredentialBrokerError::SecretMissing { .. }));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn broker_says_a_token_credential_has_no_value_yet() {
        let mut request = credential_request("tracker-token", None);
        request.access_token_secret = None;
        let broker = broker_with(request, None).await;

        let error = broker
            .bearer_token(
                &CredentialId::new("tracker-token"),
                &mcp_audience("https://crm.example.com/mcp"),
            )
            .await
            .expect_err("a credential without a value must fail");

        assert_eq!(
            error,
            CredentialBrokerError::ValueNotSet {
                credential_id: CredentialId::new("tracker-token"),
            }
        );
        assert_eq!(
            error.to_string(),
            "credential tracker-token has no value yet; set it under Credentials or with lightspeed credential replace"
        );
    }

    struct CountingTokenClient {
        responses: Mutex<Vec<Result<OAuthTokenResponse, OAuthTokenError>>>,
        calls: AtomicI64,
    }

    impl CountingTokenClient {
        fn new(responses: Vec<Result<OAuthTokenResponse, OAuthTokenError>>) -> Self {
            Self {
                responses: Mutex::new(responses),
                calls: AtomicI64::new(0),
            }
        }
    }

    #[async_trait]
    impl OAuthTokenClient for CountingTokenClient {
        async fn request_token(
            &self,
            _request: &OAuthTokenRequest,
        ) -> Result<OAuthTokenResponse, OAuthTokenError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let mut responses = self.responses.lock().expect("lock");
            if responses.is_empty() {
                return Err(OAuthTokenError::Http {
                    status: None,
                    message: "no scripted response".to_owned(),
                });
            }
            responses.remove(0)
        }
    }

    struct OAuthHarness {
        broker: RegistryTokenBroker,
        credentials: Arc<InMemoryCredentialStore>,
        secrets: Arc<InMemorySecretStore>,
        token_client: Arc<CountingTokenClient>,
        now: Arc<AtomicI64>,
    }

    /// An OAuth credential whose access token expires at 1_000 with a stored
    /// refresh token, behind a broker whose clock starts at `now`.
    async fn oauth_harness(
        responses: Vec<Result<OAuthTokenResponse, OAuthTokenError>>,
        now: i64,
    ) -> OAuthHarness {
        let credentials = Arc::new(InMemoryCredentialStore::new());
        let secrets = Arc::new(InMemorySecretStore::new());
        let clients = Arc::new(InMemoryOAuthClientStore::new());
        clients
            .create_oauth_client(CreateOAuthClientRecord {
                client_id: OAuthClientId::new("crm"),
                provider_id: "crm".to_owned(),
                provider_kind: CredentialProviderKind::McpOAuth,
                display_name: None,
                authorization_endpoint: "https://as.example.com/authorize".to_owned(),
                token_endpoint: "https://as.example.com/token".to_owned(),
                remote_client_id: "client-1".to_owned(),
                client_secret: None,
                token_endpoint_auth_method: TokenEndpointAuthMethod::None,
                scopes_default: Vec::new(),
                audience: Some("https://crm.example.com/mcp".to_owned()),
                authorization_server_issuer: None,
                authorization_response_iss_parameter_supported: false,
                authorization_server_scopes_supported: Vec::new(),
                created_at_ms: 10,
            })
            .await
            .expect("create client");
        credentials
            .create_credential(CreateCredentialRecord {
                credential_id: CredentialId::new("cred_oauth"),
                provider_id: "crm".to_owned(),
                provider_kind: CredentialProviderKind::McpOAuth,
                exposure: crate::CredentialExposure::Brokered,
                created_by: api::Attribution::Local,
                display_name: None,
                subject_hint: None,
                scopes: Vec::new(),
                audience: Some("https://crm.example.com/mcp".to_owned()),
                access_token_secret: Some(SecretId::new("authsec_access")),
                refresh_token_secret: Some(SecretId::new("authsec_refresh")),
                oauth_client: Some(OAuthClientId::new("crm")),
                expires_at_ms: Some(1_000),
                status: CredentialStatus::Active,
                metadata: serde_json::Value::Object(Default::default()),
                created_at_ms: 10,
            })
            .await
            .expect("create credential");
        for (id, kind, value) in [
            ("authsec_access", SECRET_KIND_OAUTH_ACCESS_TOKEN, "at-old"),
            ("authsec_refresh", SECRET_KIND_OAUTH_REFRESH_TOKEN, "rt-old"),
        ] {
            secrets
                .put_secret(PutSecretRecord {
                    secret_id: SecretId::new(id),
                    secret_kind: kind.to_owned(),
                    value: SecretValue::new(value),
                    created_at_ms: 10,
                })
                .await
                .expect("put secret");
        }
        let token_client = Arc::new(CountingTokenClient::new(responses));
        let now = Arc::new(AtomicI64::new(now));
        let now_for_fn = now.clone();
        let broker = RegistryTokenBroker::new(
            credentials.clone(),
            secrets.clone(),
            Arc::new(InMemoryCredentialLocks::new()),
        )
        .with_oauth_refresh(
            OAuthRefreshRuntime::new(clients, token_client.clone()).with_expiry_margin_ms(100),
        )
        .with_now_fn(Arc::new(move || now_for_fn.load(Ordering::SeqCst)));
        OAuthHarness {
            broker,
            credentials,
            secrets,
            token_client,
            now,
        }
    }

    fn refreshed_response(access: &str, refresh: Option<&str>) -> OAuthTokenResponse {
        OAuthTokenResponse {
            access_token: SecretValue::new(access),
            token_type: "bearer".to_owned(),
            expires_in_secs: Some(3_600),
            refresh_token: refresh.map(SecretValue::new),
            scope: None,
        }
    }

    fn oauth_credential_id() -> CredentialId {
        CredentialId::new("cred_oauth")
    }

    #[tokio::test]
    async fn fresh_oauth_tokens_resolve_without_refresh() {
        let harness = oauth_harness(Vec::new(), 500).await;

        let token = harness
            .broker
            .bearer_token(
                &oauth_credential_id(),
                &mcp_audience("https://crm.example.com/mcp"),
            )
            .await
            .expect("resolve token");

        assert_eq!(token.expose(), "at-old");
        assert_eq!(harness.token_client.calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn expired_oauth_tokens_refresh_and_rotate_secrets() {
        let harness = oauth_harness(
            vec![Ok(refreshed_response("at-new", Some("rt-new")))],
            2_000,
        )
        .await;

        let token = harness
            .broker
            .bearer_token(
                &oauth_credential_id(),
                &mcp_audience("https://crm.example.com/mcp"),
            )
            .await
            .expect("refresh and resolve");

        assert_eq!(token.expose(), "at-new");
        assert_eq!(harness.token_client.calls.load(Ordering::SeqCst), 1);

        let credential = harness
            .credentials
            .read_credential(&oauth_credential_id())
            .await
            .expect("credential");
        assert_eq!(credential.expires_at_ms, Some(2_000 + 3_600_000));
        let access_secret = credential.access_token_secret.expect("access secret");
        let refresh_secret = credential.refresh_token_secret.expect("refresh secret");
        assert_ne!(access_secret.as_str(), "authsec_access");
        assert_ne!(refresh_secret.as_str(), "authsec_refresh");
        let (_, access) = harness
            .secrets
            .read_secret(&access_secret)
            .await
            .expect("new access secret");
        assert_eq!(access.expose(), "at-new");
        let (_, refresh) = harness
            .secrets
            .read_secret(&refresh_secret)
            .await
            .expect("new refresh secret");
        assert_eq!(refresh.expose(), "rt-new");
        // Old secrets are gone.
        assert!(matches!(
            harness
                .secrets
                .read_secret(&SecretId::new("authsec_access"))
                .await,
            Err(CredentialRegistryError::SecretNotFound { .. })
        ));
        assert!(matches!(
            harness
                .secrets
                .read_secret(&SecretId::new("authsec_refresh"))
                .await,
            Err(CredentialRegistryError::SecretNotFound { .. })
        ));
    }

    #[tokio::test]
    async fn refresh_without_rotation_keeps_the_existing_refresh_token() {
        let harness = oauth_harness(vec![Ok(refreshed_response("at-new", None))], 2_000).await;

        harness
            .broker
            .bearer_token(
                &oauth_credential_id(),
                &mcp_audience("https://crm.example.com/mcp"),
            )
            .await
            .expect("refresh and resolve");

        let credential = harness
            .credentials
            .read_credential(&oauth_credential_id())
            .await
            .expect("credential");
        assert_eq!(
            credential.refresh_token_secret,
            Some(SecretId::new("authsec_refresh"))
        );
        let (_, refresh) = harness
            .secrets
            .read_secret(&SecretId::new("authsec_refresh"))
            .await
            .expect("refresh token kept");
        assert_eq!(refresh.expose(), "rt-old");
    }

    #[tokio::test]
    async fn tokens_inside_the_margin_refresh_proactively() {
        // expires at 1_000, margin 100: now=950 is within the margin.
        let harness = oauth_harness(vec![Ok(refreshed_response("at-new", None))], 950).await;

        let token = harness
            .broker
            .bearer_token(
                &oauth_credential_id(),
                &mcp_audience("https://crm.example.com/mcp"),
            )
            .await
            .expect("refresh and resolve");

        assert_eq!(token.expose(), "at-new");
        assert_eq!(harness.token_client.calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn invalid_grant_refresh_marks_needs_reauth() {
        let harness = oauth_harness(
            vec![Err(OAuthTokenError::InvalidGrant {
                description: Some("revoked".to_owned()),
            })],
            2_000,
        )
        .await;

        let error = harness
            .broker
            .bearer_token(
                &oauth_credential_id(),
                &mcp_audience("https://crm.example.com/mcp"),
            )
            .await
            .expect_err("dead refresh token must fail");

        assert!(matches!(
            error,
            CredentialBrokerError::CredentialNotActive {
                status: CredentialStatus::NeedsReauth,
                ..
            }
        ));
        let credential = harness
            .credentials
            .read_credential(&oauth_credential_id())
            .await
            .expect("credential");
        assert_eq!(credential.status, CredentialStatus::NeedsReauth);
    }

    #[tokio::test]
    async fn transient_refresh_failures_fall_back_to_a_still_valid_token() {
        // Inside the margin (token valid until 1_000, now 950): a network
        // failure must not fail the call while the stored token still works.
        let harness = oauth_harness(
            vec![Err(OAuthTokenError::Http {
                status: Some(503),
                message: "unavailable".to_owned(),
            })],
            950,
        )
        .await;

        let token = harness
            .broker
            .bearer_token(
                &oauth_credential_id(),
                &mcp_audience("https://crm.example.com/mcp"),
            )
            .await
            .expect("fall back to stored token");

        assert_eq!(token.expose(), "at-old");
    }

    #[tokio::test]
    async fn transient_refresh_failures_error_once_the_token_is_expired() {
        let harness = oauth_harness(
            vec![Err(OAuthTokenError::Http {
                status: Some(503),
                message: "unavailable".to_owned(),
            })],
            2_000,
        )
        .await;

        let error = harness
            .broker
            .bearer_token(
                &oauth_credential_id(),
                &mcp_audience("https://crm.example.com/mcp"),
            )
            .await
            .expect_err("expired token with failing refresh must error");

        assert!(matches!(error, CredentialBrokerError::RefreshFailed { .. }));
        assert!(error.is_temporary());
    }

    #[test]
    fn only_a_missing_answer_or_an_overloaded_service_is_temporary() {
        for status in [None, Some(408), Some(429), Some(500), Some(503), Some(599)] {
            assert!(http_failure_is_temporary(status), "{status:?}");
        }
        for status in [302, 400, 401, 403, 404, 409, 422, 600] {
            assert!(!http_failure_is_temporary(Some(status)), "{status}");
        }
    }

    #[tokio::test]
    async fn a_refused_refresh_is_not_temporary() {
        let refused = |error: &str| OAuthTokenError::Protocol {
            error: error.to_owned(),
            description: None,
        };
        for (response, temporary) in [
            (refused("invalid_client"), false),
            (refused("temporarily_unavailable"), true),
            (
                OAuthTokenError::Http {
                    status: Some(403),
                    message: "forbidden".to_owned(),
                },
                false,
            ),
            (
                OAuthTokenError::InvalidResponse {
                    message: "no token".to_owned(),
                },
                false,
            ),
            (
                OAuthTokenError::Http {
                    status: None,
                    message: "connection refused".to_owned(),
                },
                true,
            ),
        ] {
            let harness = oauth_harness(vec![Err(response.clone())], 2_000).await;
            let error = harness
                .broker
                .bearer_token(
                    &oauth_credential_id(),
                    &mcp_audience("https://crm.example.com/mcp"),
                )
                .await
                .expect_err("the refresh fails");
            assert_eq!(error.is_temporary(), temporary, "{response}");
        }
    }

    #[tokio::test]
    async fn concurrent_resolutions_refresh_single_flight() {
        let harness = oauth_harness(
            vec![
                Ok(refreshed_response("at-new", Some("rt-new"))),
                Ok(refreshed_response("at-second", Some("rt-second"))),
            ],
            2_000,
        )
        .await;
        // After the first refresh the new expiry (2_000 + 3_600_000) makes
        // the token fresh, so the second caller serves it from the store.
        harness.now.store(2_000, Ordering::SeqCst);

        let broker = harness.broker.clone();
        let first = tokio::spawn(async move {
            broker
                .bearer_token(
                    &oauth_credential_id(),
                    &mcp_audience("https://crm.example.com/mcp"),
                )
                .await
        });
        let second = harness
            .broker
            .bearer_token(
                &oauth_credential_id(),
                &mcp_audience("https://crm.example.com/mcp"),
            )
            .await
            .expect("second resolution");
        let first = first.await.expect("join").expect("first resolution");

        assert_eq!(first.expose(), "at-new");
        assert_eq!(second.expose(), "at-new");
        assert_eq!(harness.token_client.calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn credentials_without_a_registered_source_fail_with_a_typed_error() {
        let credentials = Arc::new(InMemoryCredentialStore::new());
        let secrets = Arc::new(InMemorySecretStore::new());
        let mut request = credential_request("cred_1", None);
        request.provider_kind = CredentialProviderKind::GitHubApp;
        request.access_token_secret = None;
        credentials
            .create_credential(request)
            .await
            .expect("create credential");
        // No source is registered for GitHubApp on a bare broker.
        let broker = RegistryTokenBroker::new(
            credentials,
            secrets,
            Arc::new(InMemoryCredentialLocks::new()),
        );

        let error = broker
            .bearer_token(
                &CredentialId::new("cred_1"),
                &mcp_audience("https://crm.example.com/mcp"),
            )
            .await
            .expect_err("missing source must fail");

        assert!(matches!(
            error,
            CredentialBrokerError::SourceNotConfigured {
                provider_kind: CredentialProviderKind::GitHubApp,
                ..
            }
        ));
    }
}
