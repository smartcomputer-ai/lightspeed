use super::*;

/// On a credential, how its token is obtained; on a provider, what it
/// configures.
/// `staticToken` is a pasted secret, sent under whatever header its consumer
/// uses. `mcpOAuth` and `customOAuth` are OAuth with discovered or configured
/// endpoints. `gitHubApp` is a GitHub App, whose installation tokens are minted
/// on demand. The `model*` kinds configure model providers; `modelEndpoint`
/// is a provider without a credential and never appears on a credential.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum CredentialProviderKind {
    StaticToken,
    McpOAuth,
    GitHubApp,
    CustomOAuth,
    ModelApiKey,
    ModelOAuth,
    ModelEndpoint,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum CredentialStatus {
    #[default]
    Active,
    NeedsReauth,
    Revoked,
    Failed,
}

/// Where a credential's plain value may go, fixed when it is created.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum CredentialExposure {
    /// The value stays inside the runtime, which attaches it to its own
    /// outbound requests (an MCP server, a model endpoint header).
    #[default]
    Brokered,
    /// The value may also be leased to a trusted service and bound into an
    /// environment, where commands receive it.
    Retrievable,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct CredentialView {
    pub credential_id: String,
    /// Id of the vault that holds the credential. A universe's own vault has
    /// the universe's id.
    pub vault: String,
    pub provider_id: String,
    pub provider_kind: CredentialProviderKind,
    pub exposure: CredentialExposure,
    /// Who created the credential. Attribution only; it confers no access.
    pub created_by: Attribution,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject_hint: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scopes: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audience: Option<String>,
    /// Whether the credential holds a secret. False for a token credential
    /// declared without one: every use of it fails until a secret is set.
    pub has_secret: bool,
    pub has_refresh_token: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_ms: Option<i64>,
    pub status: CredentialStatus,
    /// Non-secret provider-specific metadata (for GitHub App installation
    /// credentials: installation id, account, permissions, repository selection).
    #[serde(default, skip_serializing_if = "metadata_is_empty")]
    pub metadata: serde_json::Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_leased_at_ms: Option<i64>,
    pub lease_count: u64,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

fn metadata_is_empty(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Null => true,
        serde_json::Value::Object(map) => map.is_empty(),
        _ => false,
    }
}

/// Create a new credential, under the given id or an allocated one; an id
/// already in use is a conflict. Without `oauth` it is a token credential;
/// with it, an OAuth token set the runtime keeps refreshing. Together with
/// [`CredentialPutParams`] this is the deliberate inbound-plaintext path:
/// `secret` and the secrets in `oauth` are encrypted on receipt and never
/// returned by any method. `Debug` output redacts them; request logging must
/// never echo these params.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct CredentialCreateParams {
    /// The vault: a universe's id for the universe's own vault, or a shared
    /// vault's UUID or handle.
    pub vault: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_id: Option<String>,
    #[serde(default)]
    pub exposure: CredentialExposure,
    /// The credential's secret.
    pub secret: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject_hint: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scopes: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audience: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_ms: Option<i64>,
    /// Non-secret, caller-defined metadata stored on the credential and returned
    /// by reads (for example which system a pasted token belongs to). Must
    /// be a JSON object; never put secret material here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<serde_json::Value>,
    /// Present when the credential is an OAuth token set the caller obtained
    /// (for example the Platform after a sign-in). `secret` is then the access
    /// token; the runtime refreshes it with these settings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oauth: Option<CredentialOAuthSettings>,
}

impl std::fmt::Debug for CredentialCreateParams {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CredentialCreateParams")
            .field("credential_id", &self.credential_id)
            .field("provider_id", &self.provider_id)
            .field("exposure", &self.exposure)
            .field("secret", &"<redacted>")
            .field("display_name", &self.display_name)
            .field("subject_hint", &self.subject_hint)
            .field("scopes", &self.scopes)
            .field("audience", &self.audience)
            .field("expires_at_ms", &self.expires_at_ms)
            .field("oauth", &self.oauth)
            .finish()
    }
}

/// How the runtime refreshes the token set of an OAuth credential.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum CredentialOAuthKind {
    /// By the MCP authorization profile: refresh requests name the
    /// credential's audience as the resource. The credential needs an
    /// audience.
    Mcp,
    /// By a plain refresh-token grant.
    Custom,
}

/// The renewal settings of an OAuth token set created through
/// `credentials/create`. `refreshToken` and `clientSecret` are encrypted on
/// receipt and never returned; `Debug` output redacts them.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct CredentialOAuthSettings {
    /// `mcp` refreshes by the MCP authorization profile (resource-bound);
    /// `custom` by a plain refresh-token grant.
    pub kind: CredentialOAuthKind,
    /// Without it the credential cannot be refreshed and needs a new sign-in
    /// once the access token expires.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
    pub token_endpoint: String,
    pub authorization_endpoint: String,
    /// Client id the authorization server issued (or the client-id metadata
    /// document URL).
    pub client_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_secret: Option<String>,
    /// Defaults to `clientSecretBasic` with a secret, `none` without.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_endpoint_auth_method: Option<TokenEndpointAuthMethod>,
    /// The authorization server's issuer identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issuer: Option<String>,
    /// Scopes the authorization server advertises.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scopes_supported: Vec<String>,
}

impl std::fmt::Debug for CredentialOAuthSettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CredentialOAuthSettings")
            .field("kind", &self.kind)
            .field(
                "refresh_token",
                &self.refresh_token.as_ref().map(|_| "<redacted>"),
            )
            .field("token_endpoint", &self.token_endpoint)
            .field("authorization_endpoint", &self.authorization_endpoint)
            .field("client_id", &self.client_id)
            .field(
                "client_secret",
                &self.client_secret.as_ref().map(|_| "<redacted>"),
            )
            .field(
                "token_endpoint_auth_method",
                &self.token_endpoint_auth_method,
            )
            .field("issuer", &self.issuer)
            .field("scopes_supported", &self.scopes_supported)
            .finish()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct CredentialCreateResponse {
    pub credential: CredentialView,
}

/// Request a current access-token lease for a retrievable credential. Callers must
/// cache only in memory until shortly before `expiresAtMs` (or for at most
/// five minutes when it is absent), re-lease after target 401/403 responses,
/// and never persist the token or place it in a workflow payload.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct CredentialLeaseParams {
    pub credential_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audience: Option<String>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct CredentialLeaseResponse {
    pub token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_ms: Option<i64>,
    pub credential_id: String,
    pub provider_kind: CredentialProviderKind,
}

impl std::fmt::Debug for CredentialLeaseResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CredentialLeaseResponse")
            .field("token", &"<redacted>")
            .field("expires_at_ms", &self.expires_at_ms)
            .field("credential_id", &self.credential_id)
            .field("provider_kind", &self.provider_kind)
            .finish()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct CredentialListParams {
    /// The vault: a universe's id for the universe's own vault, or a shared
    /// vault's UUID or handle.
    pub vault: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<CredentialStatus>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct CredentialListResponse {
    #[serde(default)]
    pub credentials: Vec<CredentialView>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct CredentialReadParams {
    /// The vault: a universe's id for the universe's own vault, or a shared
    /// vault's UUID or handle.
    pub vault: String,
    pub credential_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct CredentialReadResponse {
    pub credential: CredentialView,
}

/// Declare a token credential (`staticToken`): its id, its settings and,
/// optionally, the secret it holds. A credential that is missing is created.
/// One that exists has its settings replaced by these (an absent field is
/// unset). Declaring it again changes nothing.
///
/// With `secret`, the credential's secret is set, or replaced when it holds a
/// different one, so MCP servers, headers, bot polls and environment
/// variables referencing the id use the new secret from their next request or
/// process. Without `secret`, a missing credential is created without one
/// (`hasSecret: false`), and an existing one keeps the secret it holds.
/// A credential without a secret can be referenced like any other, but every
/// use of it fails until a secret is set by declaring it again with `secret`.
///
/// `secret` is encrypted on receipt and never returned; `Debug` output redacts
/// it and request logging must never echo these params.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct CredentialPutParams {
    /// The vault: a universe's id for the universe's own vault, or a shared
    /// vault's UUID or handle.
    pub vault: String,
    pub credential_id: String,
    /// Label recorded on the credential; `static` when absent. It cannot be
    /// changed afterwards.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_id: Option<String>,
    /// Whether the plain secret may be leased to a service or bound into an
    /// environment. It cannot be changed afterwards.
    #[serde(default)]
    pub exposure: CredentialExposure,
    /// The credential's secret. Absent creates a missing credential without
    /// one and keeps the secret of one that exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject_hint: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scopes: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audience: Option<String>,
    /// When the secret expires. Absent means it does not expire.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_ms: Option<i64>,
    /// Non-secret, caller-defined metadata. Must be a JSON object; never put
    /// secret material here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<serde_json::Value>,
    /// Report what the declaration would do without doing it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub dry_run: bool,
}

impl std::fmt::Debug for CredentialPutParams {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CredentialPutParams")
            .field("credential_id", &self.credential_id)
            .field("provider_id", &self.provider_id)
            .field("exposure", &self.exposure)
            .field("secret", &self.secret.as_ref().map(|_| "<redacted>"))
            .field("display_name", &self.display_name)
            .field("subject_hint", &self.subject_hint)
            .field("scopes", &self.scopes)
            .field("audience", &self.audience)
            .field("expires_at_ms", &self.expires_at_ms)
            .field("dry_run", &self.dry_run)
            .finish()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct CredentialPutResponse {
    /// The credential as declared: as it is now, or as it would be for a
    /// dry run.
    pub credential: CredentialView,
    /// False when the credential already existed.
    pub created: bool,
    /// True when the secret of a credential that already existed changed:
    /// it held a different one, or it had none and `secret` set its first.
    pub secret_replaced: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct CredentialRevokeParams {
    /// The vault: a universe's id for the universe's own vault, or a shared
    /// vault's UUID or handle.
    pub vault: String,
    pub credential_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct CredentialRevokeResponse {
    pub credential: CredentialView,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum TokenEndpointAuthMethod {
    #[default]
    ClientSecretBasic,
    ClientSecretPost,
    None,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum CredentialProviderStatus {
    #[default]
    Active,
    NeedsConfiguration,
    Disabled,
}

/// Non-secret, provider-specific configuration. New providers add a
/// variant, not a table.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type")]
pub enum CredentialProviderConfigView {
    #[serde(rename = "githubApp", rename_all = "camelCase")]
    GitHubApp {
        app_id: String,
        api_base_url: String,
    },
    /// Stored model provider API key (`model:<provider_id>` rows). The key itself
    /// is the provider's secret and never appears in views.
    #[serde(rename = "modelApiKey", rename_all = "camelCase")]
    ModelApiKey {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        endpoint: Option<ModelEndpointConfig>,
    },
    /// Model provider backed by an OAuth credential: provider calls send the
    /// bound credential's access token as an OAuth bearer token.
    #[serde(rename = "modelOAuth", rename_all = "camelCase")]
    ModelOAuth {
        credential_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        audience: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        endpoint: Option<ModelEndpointConfig>,
    },
    /// Credentialless OpenAI-compatible endpoint.
    #[serde(rename = "modelEndpoint", rename_all = "camelCase")]
    ModelEndpoint { endpoint: ModelEndpointConfig },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ModelEndpointConfig {
    pub base_url: String,
    /// Extra request headers sent on every request to the endpoint, alongside
    /// the provider's own credential. Names are case-insensitive and stored
    /// lowercased; transport headers and `authorization` are reserved.
    /// `api-key`, `x-api-key` and `proxy-authorization` carry a secret and
    /// accept only a `credential` value.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, RequestHeader>,
    pub api_kinds: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type")]
pub enum CredentialProviderConfigInput {
    #[serde(rename = "githubApp", rename_all = "camelCase")]
    GitHubApp {
        app_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        api_base_url: Option<String>,
    },
    /// Stored model provider API key; the key arrives via `secret` and is
    /// encrypted on receipt. Declared without it (`providers/put`),
    /// the provider waits for its key and every use of it fails until one is
    /// set.
    #[serde(rename = "modelApiKey", rename_all = "camelCase")]
    ModelApiKey {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        endpoint: Option<ModelEndpointConfig>,
    },
    /// Bind an existing credential as a model provider credential. No
    /// `secret` is accepted; the credential's tokens stay in the
    /// credential store.
    #[serde(rename = "modelOAuth", rename_all = "camelCase")]
    ModelOAuth {
        credential_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        audience: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        endpoint: Option<ModelEndpointConfig>,
    },
    /// Register an endpoint that requires no provider credential.
    #[serde(rename = "modelEndpoint", rename_all = "camelCase")]
    ModelEndpoint { endpoint: ModelEndpointConfig },
}

impl CredentialProviderConfigInput {
    /// Resolve the ID in a provider declaration to its credential registry ID.
    pub fn registry_id(&self, provider_id: &str) -> String {
        match self {
            Self::GitHubApp { .. } => provider_id.to_owned(),
            Self::ModelApiKey { .. } | Self::ModelOAuth { .. } | Self::ModelEndpoint { .. } => {
                model_provider_registry_id(provider_id)
            }
        }
    }
}

/// Accept either the model selection's provider ID or its full credential registry ID.
pub fn model_provider_registry_id(provider_id: &str) -> String {
    if provider_id.starts_with("model:") {
        provider_id.to_owned()
    } else {
        format!("model:{provider_id}")
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct CredentialProviderView {
    /// Credential registry ID. Use this exact value for generic provider reads,
    /// deletes, and credential references. Model providers return `model:<id>`.
    pub provider_id: String,
    /// Id of the vault that holds the provider. A universe's own vault has
    /// the universe's id.
    pub vault: String,
    pub provider_kind: CredentialProviderKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    pub config: CredentialProviderConfigView,
    /// Whether a secret (an API key or a GitHub App's private key) is stored.
    /// False for a `modelApiKey` provider declared without its API key: every
    /// use of it fails until one is set.
    pub has_secret: bool,
    /// Whether a model API key provider's stored key may be bound into an
    /// environment of a universe that can use the provider.
    pub bindable: bool,
    pub status: CredentialProviderStatus,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

/// Register a credential provider. `secret` (a model API key, or for GitHub
/// Apps the private key PEM) is the third deliberate inbound-plaintext path: it is encrypted
/// on receipt and never returned by any method. `Debug` output redacts it;
/// request logging must never echo these params.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct CredentialProviderCreateParams {
    /// The vault: a universe's id for the universe's own vault, or a shared
    /// vault's UUID or handle.
    pub vault: String,
    /// For a model provider, `openai` and `model:openai` register the same
    /// credential registry ID, `model:openai`. GitHub App IDs are used as supplied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    pub config: CredentialProviderConfigInput,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret: Option<String>,
    /// Whether a model API key provider's stored key may be bound into an
    /// environment. Omit it to allow it: a provider is created only in a
    /// universe's own vault, where that is the default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bindable: Option<bool>,
}

impl std::fmt::Debug for CredentialProviderCreateParams {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CredentialProviderCreateParams")
            .field("provider_id", &self.provider_id)
            .field("display_name", &self.display_name)
            .field("config", &self.config)
            .field("secret", &self.secret.as_ref().map(|_| "<redacted>"))
            .field("bindable", &self.bindable)
            .finish()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct CredentialProviderCreateResponse {
    pub provider: CredentialProviderView,
}

/// Declare a provider: its id, its configuration and, optionally, its
/// secret. A provider that is missing is created. One that exists is
/// rewritten in place as if it were created again under the same id, where
/// it differs: the new settings are validated before anything changes, so a
/// rejected declaration leaves the provider as it was, and sessions and
/// environment variables referencing the id keep working throughout.
/// Declaring it again changes nothing.
///
/// The secret is managed apart from the settings: a declaration without
/// `secret` keeps the stored one, so a provider whose key was set in the
/// UI keeps it however often its settings are declared. A `modelApiKey`
/// provider may be created without its API key (`hasSecret: false`): it
/// can be referenced like any other, but every use of it fails until a key is
/// set by declaring it again with `secret`. A GitHub App cannot be
/// created without its private key. A provider that needs no key is a
/// `modelEndpoint`; changing an existing provider to a kind that takes no
/// secret removes the one it held.
///
/// `secret` is encrypted on receipt and never returned; `Debug` output
/// redacts it.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct CredentialProviderPutParams {
    /// The vault: a universe's id for the universe's own vault, or a shared
    /// vault's UUID or handle.
    pub vault: String,
    /// For a model provider, `openai` and `model:openai` declare the same
    /// credential registry ID, `model:openai`. GitHub App IDs are used as supplied.
    pub provider_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    pub config: CredentialProviderConfigInput,
    /// The provider's secret (a model API key, or a GitHub App's private
    /// key PEM): set, or replaced when the stored one differs. Omit to keep
    /// the stored secret; a missing `modelApiKey` provider is then
    /// created without its API key. Only the kinds that take a secret
    /// accept one. Excludes `clearSecret`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret: Option<String>,
    /// Remove the stored secret, leaving a `modelApiKey` provider without
    /// its API key until one is set again. Only for the kinds that take a
    /// secret, and refused for a GitHub App, which needs its private key.
    /// Excludes `secret`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub clear_secret: bool,
    /// Whether a model API key provider's stored key may be bound into an
    /// environment. Omit it to keep the current setting; a new provider
    /// then takes the vault's default: allowed in a universe's own vault,
    /// refused in a shared vault.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bindable: Option<bool>,
    /// Report what the declaration would do without doing it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub dry_run: bool,
}

impl std::fmt::Debug for CredentialProviderPutParams {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CredentialProviderPutParams")
            .field("provider_id", &self.provider_id)
            .field("display_name", &self.display_name)
            .field("config", &self.config)
            .field("secret", &self.secret.as_ref().map(|_| "<redacted>"))
            .field("clear_secret", &self.clear_secret)
            .field("bindable", &self.bindable)
            .field("dry_run", &self.dry_run)
            .finish()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct CredentialProviderPutResponse {
    /// The provider as declared: as it is now, or as it would be for a dry
    /// run.
    pub provider: CredentialProviderView,
    /// False when the provider already existed.
    pub created: bool,
    /// True when the secret of a provider that already existed changed:
    /// it held a different one, it had none and `secret` set its first,
    /// or it lost the one it held (`clearSecret`, or a change to a kind
    /// that takes none). False when `secret` was left out and the stored
    /// one kept.
    pub secret_replaced: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct CredentialProviderListParams {
    /// The vault: a universe's id for the universe's own vault, or a shared
    /// vault's UUID or handle.
    pub vault: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct CredentialProviderListResponse {
    #[serde(default)]
    pub providers: Vec<CredentialProviderView>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct CredentialProviderReadParams {
    /// The vault: a universe's id for the universe's own vault, or a shared
    /// vault's UUID or handle.
    pub vault: String,
    pub provider_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct CredentialProviderReadResponse {
    pub provider: CredentialProviderView,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct CredentialProviderDeleteParams {
    /// The vault: a universe's id for the universe's own vault, or a shared
    /// vault's UUID or handle.
    pub vault: String,
    pub provider_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct CredentialProviderDeleteResponse {
    pub provider: CredentialProviderView,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct GitHubInstallationView {
    pub installation_id: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_login: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository_selection: Option<String>,
    /// Fine-grained permission map as GitHub reports it.
    #[serde(default, skip_serializing_if = "serde_json::Value::is_null")]
    pub permissions: serde_json::Value,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ProviderInstallationListParams {
    /// The vault: a universe's id for the universe's own vault, or a shared
    /// vault's UUID or handle.
    pub vault: String,
    pub provider_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ProviderInstallationListResponse {
    #[serde(default)]
    pub installations: Vec<GitHubInstallationView>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ProviderInstallationConnectParams {
    /// The vault: a universe's id for the universe's own vault, or a shared
    /// vault's UUID or handle.
    pub vault: String,
    pub provider_id: String,
    /// The installation to connect, by GitHub's installation id. With
    /// neither this nor `account`, the App's only installation is connected,
    /// and an App installed on several accounts is refused, naming them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installation_id: Option<i64>,
    /// The installation to connect, by the login of the GitHub user or
    /// organization the App is installed on (case-insensitive).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default)]
    pub exposure: CredentialExposure,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ProviderInstallationConnectResponse {
    pub credential: CredentialView,
}
