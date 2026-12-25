//! MCP OAuth protocol adapter for refresh.
//!
//! Tokens are obtained outside the runtime. `rmcp` owns the MCP refresh wire
//! behavior (resource binding, scope handling, client authentication) and the
//! parsing of `WWW-Authenticate` challenges. Lightspeed keeps the renewal
//! settings, encrypted secrets, credentials, and broker authority.

use std::collections::HashMap;
use std::sync::Arc;

use rmcp::transport::auth::{
    AuthError as RmcpAuthError, AuthorizationManager, AuthorizationMetadata, CredentialStore,
    InMemoryCredentialStore, OAuthClientConfig, OAuthHttpClient, OAuthHttpClientFuture,
    OAuthHttpRequest, StoredCredentials, WWWAuthenticateParams,
};
use thiserror::Error;

use crate::{
    OAuthTokenError, OAuthTokenGrant, OAuthTokenRequest, OAuthTokenResponse, PinnedHttpPolicy,
    PrivateNetworkList, TokenEndpointAuthMethod,
};

pub use rmcp::transport::auth::OAuthHttpClient as OAuthMetadataClient;

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum McpOAuthError {
    #[error("MCP OAuth protocol operation failed: {message}")]
    Protocol { message: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpOAuthChallenge {
    pub resource_metadata_url: Option<String>,
    pub required_scopes: Vec<String>,
    pub insufficient_scope: bool,
    pub invalid_token: bool,
}

pub fn parse_mcp_oauth_challenge(
    header: &str,
    server_url: &str,
) -> Result<McpOAuthChallenge, McpOAuthError> {
    let base = reqwest::Url::parse(server_url).map_err(|_| McpOAuthError::Protocol {
        message: "MCP server URL is invalid".to_owned(),
    })?;
    let parsed = WWWAuthenticateParams::parse(header, &base);
    Ok(McpOAuthChallenge {
        resource_metadata_url: parsed
            .resource_metadata_url
            .as_ref()
            .map(|url| url.to_string()),
        required_scopes: parsed
            .scope
            .as_deref()
            .unwrap_or_default()
            .split_whitespace()
            .map(str::to_owned)
            .collect(),
        insufficient_scope: parsed.is_insufficient_scope(),
        invalid_token: parsed.is_invalid_token(),
    })
}

pub struct HttpOAuthMetadataClient {
    policy: PinnedHttpPolicy,
}

impl HttpOAuthMetadataClient {
    pub fn new() -> Result<Self, McpOAuthError> {
        Ok(Self {
            policy: PinnedHttpPolicy::public_only(),
        })
    }

    /// A client that reaches public HTTPS endpoints plus the deployment's
    /// listed private destinations. Every request names its own URL (a token
    /// endpoint need not share the MCP server's host), and each URL is judged
    /// on its own.
    pub fn with_private_networks(private_networks: PrivateNetworkList) -> Self {
        Self {
            policy: PinnedHttpPolicy::public_only().with_private_networks(private_networks),
        }
    }

    pub fn policy(&self) -> &PinnedHttpPolicy {
        &self.policy
    }
}

impl OAuthHttpClient for HttpOAuthMetadataClient {
    fn execute(&self, request: OAuthHttpRequest) -> OAuthHttpClientFuture<'_> {
        self.policy.execute(request)
    }
}

fn sanitize_rmcp_error(error: RmcpAuthError) -> String {
    match error {
        RmcpAuthError::AuthorizationServerMismatch {
            expected_issuer,
            received_issuer,
        } => format!(
            "authorization server issuer mismatch: expected {expected_issuer}, received {received_issuer}"
        ),
        RmcpAuthError::AuthorizationServerMissingIssuer { expected_issuer } => {
            format!("authorization response is missing required issuer {expected_issuer}")
        }
        RmcpAuthError::TokenRefreshRejected(_) => "refresh token was rejected".to_owned(),
        RmcpAuthError::InsufficientScope { required_scope, .. } => {
            format!("additional consent is required for scope {required_scope}")
        }
        _ => "remote OAuth operation failed".to_owned(),
    }
}

#[derive(Clone, Debug)]
pub struct McpOAuthTokenContext {
    pub authorization_endpoint: String,
    pub issuer: Option<String>,
    pub require_issuer: bool,
    pub scopes_supported: Vec<String>,
    pub requested_scopes: Vec<String>,
}

pub(crate) async fn request_rmcp_token(
    http: Arc<dyn OAuthMetadataClient>,
    request: &OAuthTokenRequest,
    context: &McpOAuthTokenContext,
) -> Result<OAuthTokenResponse, OAuthTokenError> {
    let OAuthTokenGrant::RefreshToken { refresh_token } = &request.grant;
    let resource = request
        .resource
        .as_deref()
        .ok_or_else(|| OAuthTokenError::InvalidResponse {
            message: "MCP OAuth token request has no resource audience".to_owned(),
        })?;
    let mut manager = AuthorizationManager::new_with_oauth_http_client(resource, http)
        .await
        .map_err(map_rmcp_token_error)?;
    manager.set_metadata(metadata_for_token_request(request, context));
    // A refresh never redirects; rmcp still needs a well-formed redirect URI.
    let mut client_config =
        OAuthClientConfig::new(request.remote_client_id.clone(), resource.to_owned())
            .with_scopes(context.requested_scopes.clone())
            .with_application_type("web");
    if let Some(secret) = &request.client_secret {
        client_config = client_config.with_client_secret(secret.expose());
    }
    manager
        .configure_client(client_config)
        .map_err(map_rmcp_token_error)?;

    // rmcp refreshes from its credential store, so seed it with the stored
    // refresh token; the access token there is never sent.
    let token_response = serde_json::from_value(serde_json::json!({
        "access_token": "lightspeed-refresh-placeholder",
        "token_type": "bearer",
        "refresh_token": refresh_token.expose(),
        "scope": context.requested_scopes.join(" "),
    }))
    .map_err(|_| OAuthTokenError::InvalidResponse {
        message: "construct MCP refresh state".to_owned(),
    })?;
    let credentials = InMemoryCredentialStore::new();
    credentials
        .save(
            StoredCredentials::new(
                request.remote_client_id.clone(),
                Some(token_response),
                context.requested_scopes.clone(),
                None,
            )
            .with_issuer(context.issuer.clone()),
        )
        .await
        .map_err(map_rmcp_token_error)?;
    manager.set_credential_store(credentials);
    let response = manager
        .refresh_token()
        .await
        .map_err(map_rmcp_token_error)?;

    let json = serde_json::to_string(&response).map_err(|_| OAuthTokenError::InvalidResponse {
        message: "decode MCP token response".to_owned(),
    })?;
    crate::oauth::parse_token_response_body(&json)
}

fn metadata_for_token_request(
    request: &OAuthTokenRequest,
    context: &McpOAuthTokenContext,
) -> AuthorizationMetadata {
    let mut additional_fields = HashMap::new();
    additional_fields.insert(
        "authorization_response_iss_parameter_supported".to_owned(),
        serde_json::Value::Bool(context.require_issuer),
    );
    additional_fields.insert(
        "token_endpoint_auth_methods_supported".to_owned(),
        serde_json::json!([match request.auth_method {
            TokenEndpointAuthMethod::ClientSecretBasic => "client_secret_basic",
            TokenEndpointAuthMethod::ClientSecretPost => "client_secret_post",
            TokenEndpointAuthMethod::None => "none",
        }]),
    );
    let mut metadata = AuthorizationMetadata::default();
    metadata.authorization_endpoint = context.authorization_endpoint.clone();
    metadata.token_endpoint = request.token_endpoint.clone();
    metadata.issuer = context.issuer.clone();
    metadata.scopes_supported = Some(context.scopes_supported.clone());
    metadata.code_challenge_methods_supported = Some(vec!["S256".to_owned()]);
    metadata.response_types_supported = Some(vec!["code".to_owned()]);
    metadata.additional_fields = additional_fields;
    metadata
}

fn map_rmcp_token_error(error: RmcpAuthError) -> OAuthTokenError {
    match error {
        RmcpAuthError::TokenRefreshRejected(_) => OAuthTokenError::InvalidGrant {
            description: Some("refresh token was rejected".to_owned()),
        },
        RmcpAuthError::AuthorizationServerMismatch { .. }
        | RmcpAuthError::AuthorizationServerMissingIssuer { .. } => OAuthTokenError::Protocol {
            error: "invalid_authorization_response_issuer".to_owned(),
            description: Some(sanitize_rmcp_error(error)),
        },
        RmcpAuthError::InsufficientScope { required_scope, .. } => OAuthTokenError::Protocol {
            error: "insufficient_scope".to_owned(),
            description: Some(format!(
                "additional consent is required for {required_scope}"
            )),
        },
        RmcpAuthError::TokenExchangeFailed(_)
        | RmcpAuthError::TokenRefreshFailed(_)
        | RmcpAuthError::HttpError(_) => OAuthTokenError::Http {
            status: None,
            message: "MCP OAuth token endpoint request failed".to_owned(),
        },
        other => OAuthTokenError::InvalidResponse {
            message: sanitize_rmcp_error(other),
        },
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::SecretValue;

    #[derive(Clone, Debug)]
    struct CapturedRequest {
        url: String,
        body: String,
    }

    /// An authorization server whose token endpoint answers every refresh
    /// with a rotated token set.
    #[derive(Default)]
    struct OAuthFixture {
        requests: Mutex<Vec<CapturedRequest>>,
    }

    impl OAuthHttpClient for OAuthFixture {
        fn execute(&self, request: OAuthHttpRequest) -> OAuthHttpClientFuture<'_> {
            Box::pin(async move {
                let url = request.request.uri().to_string();
                let body = String::from_utf8_lossy(request.request.body()).to_string();
                self.requests.lock().unwrap().push(CapturedRequest {
                    url: url.clone(),
                    body,
                });
                let (status, body) =
                    if request.request.method() == "POST" && url == "https://login.example/token" {
                        (
                            200,
                            serde_json::to_vec(&serde_json::json!({
                                "access_token": "access-token",
                                "token_type": "bearer",
                                "expires_in": 3600,
                                "refresh_token": "refresh-token",
                                "scope": "tools.read offline_access"
                            }))
                            .unwrap(),
                        )
                    } else {
                        (404, Vec::new())
                    };
                Ok(oauth2::http::Response::builder()
                    .status(status)
                    .header("content-type", "application/json")
                    .body(body)
                    .unwrap())
            })
        }
    }

    fn refresh_request(token_endpoint: &str) -> OAuthTokenRequest {
        OAuthTokenRequest {
            token_endpoint: token_endpoint.to_owned(),
            remote_client_id: "registered-client".to_owned(),
            client_secret: Some(SecretValue::new("registered-secret")),
            auth_method: TokenEndpointAuthMethod::ClientSecretPost,
            grant: OAuthTokenGrant::RefreshToken {
                refresh_token: SecretValue::new("old-refresh-token"),
            },
            resource: Some("https://mcp.example/mcp".to_owned()),
            mcp: None,
        }
    }

    fn token_context() -> McpOAuthTokenContext {
        McpOAuthTokenContext {
            authorization_endpoint: "https://login.example/authorize".to_owned(),
            issuer: Some("https://login.example".to_owned()),
            require_issuer: true,
            scopes_supported: vec!["tools.read".to_owned(), "offline_access".to_owned()],
            requested_scopes: vec!["tools.read".to_owned()],
        }
    }

    #[test]
    fn challenges_are_parsed_by_rmcp() {
        let challenge = parse_mcp_oauth_challenge(
            r#"Bearer resource_metadata="https://mcp.example/.well-known/oauth-protected-resource", error="insufficient_scope", scope="tools.read tools.write""#,
            "https://mcp.example/mcp",
        )
        .unwrap();
        assert!(challenge.insufficient_scope);
        assert!(!challenge.invalid_token);
        assert_eq!(challenge.required_scopes, ["tools.read", "tools.write"]);
        assert_eq!(
            challenge.resource_metadata_url.as_deref(),
            Some("https://mcp.example/.well-known/oauth-protected-resource")
        );
    }

    /// The real client is asked to refresh at a loopback token endpoint the
    /// list does not name. The refusal has to come from the address check,
    /// before a connection is opened, or the list would not bound what a
    /// stored token endpoint can reach.
    #[tokio::test(flavor = "current_thread")]
    async fn unlisted_private_token_endpoint_is_refused_before_any_connection() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind fixture");
        let port = listener.local_addr().expect("fixture address").port();
        let http = HttpOAuthMetadataClient::with_private_networks(
            crate::PrivateNetworkList::parse("10.0.0.0/8,mcp.internal").expect("list"),
        );

        request_rmcp_token(
            Arc::new(http),
            &refresh_request(&format!("https://127.0.0.1:{port}/token")),
            &token_context(),
        )
        .await
        .expect_err("an unlisted private token endpoint is out of reach");
        let connection =
            tokio::time::timeout(std::time::Duration::from_millis(50), listener.accept()).await;
        assert!(connection.is_err(), "no connection may be attempted");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn client_judges_each_oauth_endpoint_by_its_own_host() {
        async fn verdict(
            http: &HttpOAuthMetadataClient,
            url: &str,
        ) -> Result<(), crate::PinnedHttpError> {
            http.policy()
                .client_for_url(&reqwest::Url::parse(url).expect("url"))
                .await
                .map(|_| ())
        }

        // The MCP server is listed; an authorization server on another
        // private host is not, and sharing a credential with a listed server
        // does not make it reachable.
        let http = HttpOAuthMetadataClient::with_private_networks(
            crate::PrivateNetworkList::parse("localhost").expect("list"),
        );
        assert_eq!(verdict(&http, "http://localhost:9/mcp").await, Ok(()));
        assert_eq!(
            verdict(&http, "https://127.0.0.1:9/token").await,
            Err(crate::PinnedHttpError::NonPublicAddress)
        );
        assert_eq!(
            verdict(&http, "http://127.0.0.1:9/token").await,
            Err(crate::PinnedHttpError::HttpsRequired)
        );

        let public_only = HttpOAuthMetadataClient::new().expect("client");
        assert_eq!(
            verdict(&public_only, "http://localhost:9/mcp").await,
            Err(crate::PinnedHttpError::HttpsRequired)
        );
        assert_eq!(
            verdict(&public_only, "https://localhost:9/mcp").await,
            Err(crate::PinnedHttpError::NonPublicAddress)
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn rmcp_refreshes_with_resource_and_client_secret() {
        let fixture = Arc::new(OAuthFixture::default());
        let response = request_rmcp_token(
            fixture.clone(),
            &refresh_request("https://login.example/token"),
            &token_context(),
        )
        .await
        .unwrap();
        assert_eq!(response.access_token.expose(), "access-token");
        assert_eq!(response.refresh_token.unwrap().expose(), "refresh-token");
        assert_eq!(response.expires_in_secs, Some(3600));

        let requests = fixture.requests.lock().unwrap();
        assert!(
            requests
                .iter()
                .all(|request| request.url == "https://login.example/token"),
            "a refresh fetches no metadata and registers nothing"
        );
        let token = requests.last().unwrap();
        assert!(token.body.contains("grant_type=refresh_token"));
        assert!(token.body.contains("refresh_token=old-refresh-token"));
        assert!(
            token
                .body
                .contains("resource=https%3A%2F%2Fmcp.example%2Fmcp")
        );
        // Without a scope, the new token has those of the original grant. Some
        // servers reject a refresh that names them.
        assert!(!token.body.contains("scope="));
        assert!(token.body.contains("client_secret=registered-secret"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn rmcp_refresh_requires_a_resource() {
        let fixture = Arc::new(OAuthFixture::default());
        let mut request = refresh_request("https://login.example/token");
        request.resource = None;

        let error = request_rmcp_token(fixture.clone(), &request, &token_context())
            .await
            .unwrap_err();

        assert!(matches!(error, OAuthTokenError::InvalidResponse { .. }));
        assert!(fixture.requests.lock().unwrap().is_empty());
    }
}
