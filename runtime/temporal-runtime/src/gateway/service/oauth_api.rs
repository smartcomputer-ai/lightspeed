//! OAuth token-set credentials: what `credentials/create` writes when it
//! carries `oauth`.
//!
//! Tokens are obtained outside the runtime; a token set arrives with the
//! settings that renew it. Those settings are kept in a renewal-settings row
//! keyed by the credential id, so each token-set credential refreshes on its
//! own. The refresh token and client secret are inbound plaintext: they are
//! drafted into encrypted secret records here and never appear in views or
//! logs.

use super::credentials_api::CredentialDraft;
use super::*;

/// What a token-set credential writes beyond its access token and its
/// credential row.
pub(super) struct OAuthTokenSetDraft {
    pub(super) refresh_secret: Option<credentials::PutSecretRecord>,
    pub(super) client_secret: Option<credentials::PutSecretRecord>,
    pub(super) client: credentials::CreateOAuthClientRecord,
}

/// The provider label a token-set credential gets when the caller names none.
pub(super) fn default_oauth_provider_id(kind: api::CredentialOAuthKind) -> &'static str {
    match kind {
        api::CredentialOAuthKind::Mcp => "mcp",
        api::CredentialOAuthKind::Custom => "oauth",
    }
}

/// Turn a drafted token credential into a token set renewed with `settings`:
/// the secret becomes the access token, and the renewal settings are drafted
/// into a row named after the credential. Validates everything the writes
/// would, so a refused token set writes nothing.
pub(super) fn oauth_token_set_draft(
    mut draft: CredentialDraft,
    settings: api::CredentialOAuthSettings,
    now_ms: i64,
) -> Result<CredentialDraft, AgentApiError> {
    let provider_kind = match settings.kind {
        api::CredentialOAuthKind::Mcp => credentials::CredentialProviderKind::McpOAuth,
        api::CredentialOAuthKind::Custom => credentials::CredentialProviderKind::CustomOAuth,
    };
    // The MCP refresh binds every token to the server's resource.
    if provider_kind == credentials::CredentialProviderKind::McpOAuth
        && draft.credential.audience.is_none()
    {
        return Err(AgentApiError::invalid_request(
            "an mcp token set needs an audience: the MCP server's resource URL",
        ));
    }
    let client_id = credentials::OAuthClientId::try_new(draft.credential.credential_id.as_str())
        .map_err(|error| {
            AgentApiError::invalid_request(format!("invalid credential id: {error}"))
        })?;
    let refresh_secret = settings
        .refresh_token
        .map(|token| oauth_secret(credentials::SECRET_KIND_OAUTH_REFRESH_TOKEN, token, now_ms))
        .transpose()?;
    let client_secret = settings
        .client_secret
        .map(|secret| oauth_secret(credentials::SECRET_KIND_OAUTH_CLIENT_SECRET, secret, now_ms))
        .transpose()?;
    let token_endpoint_auth_method = settings.token_endpoint_auth_method.map_or_else(
        || {
            if client_secret.is_some() {
                credentials::TokenEndpointAuthMethod::ClientSecretBasic
            } else {
                credentials::TokenEndpointAuthMethod::None
            }
        },
        registry_token_endpoint_auth_method,
    );
    let client = credentials::CreateOAuthClientRecord {
        client_id: client_id.clone(),
        provider_id: draft.credential.provider_id.clone(),
        provider_kind,
        display_name: draft.credential.display_name.clone(),
        authorization_endpoint: settings.authorization_endpoint,
        token_endpoint: settings.token_endpoint,
        remote_client_id: settings.client_id,
        client_secret: client_secret
            .as_ref()
            .map(|secret| secret.secret_id.clone()),
        token_endpoint_auth_method,
        scopes_default: Vec::new(),
        audience: draft.credential.audience.clone(),
        authorization_server_issuer: settings.issuer,
        // The issuer parameter is checked by whoever ran the sign-in; a
        // refresh never sees one.
        authorization_response_iss_parameter_supported: false,
        authorization_server_scopes_supported: settings.scopes_supported,
        created_at_ms: now_ms,
    };

    if let Some(access) = draft.secret.as_mut() {
        access.secret_kind = credentials::SECRET_KIND_OAUTH_ACCESS_TOKEN.to_owned();
    }
    draft.credential.provider_kind = provider_kind;
    draft.credential.refresh_token_secret = refresh_secret
        .as_ref()
        .map(|secret| secret.secret_id.clone());
    draft.credential.oauth_client = Some(client_id);

    for secret in refresh_secret.iter().chain(client_secret.iter()) {
        secret.validate().map_err(map_credential_error)?;
    }
    client
        .clone()
        .into_record()
        .validate()
        .map_err(map_credential_error)?;
    draft
        .credential
        .clone()
        .into_record()
        .validate()
        .map_err(map_credential_error)?;
    draft.oauth = Some(OAuthTokenSetDraft {
        refresh_secret,
        client_secret,
        client,
    });
    Ok(draft)
}

fn oauth_secret(
    kind: &str,
    value: String,
    now_ms: i64,
) -> Result<credentials::PutSecretRecord, AgentApiError> {
    let secret_id =
        credentials::SecretId::try_new(credentials::random_credential_id("authsec_"))
            .map_err(|error| AgentApiError::internal(format!("generate secret id: {error}")))?;
    Ok(credentials::PutSecretRecord {
        secret_id,
        secret_kind: kind.to_owned(),
        value: credentials::SecretValue::new(value),
        created_at_ms: now_ms,
    })
}

fn registry_token_endpoint_auth_method(
    value: api::TokenEndpointAuthMethod,
) -> credentials::TokenEndpointAuthMethod {
    match value {
        api::TokenEndpointAuthMethod::ClientSecretBasic => {
            credentials::TokenEndpointAuthMethod::ClientSecretBasic
        }
        api::TokenEndpointAuthMethod::ClientSecretPost => {
            credentials::TokenEndpointAuthMethod::ClientSecretPost
        }
        api::TokenEndpointAuthMethod::None => credentials::TokenEndpointAuthMethod::None,
    }
}
