//! A token set obtained outside the runtime, handed over through
//! `credentials/create` and bound to an OAuth-protected MCP server: the
//! runtime uses it, refreshes it bound to the server's resource, persists the
//! rotated refresh token, and marks it for reconnection when the
//! authorization server rejects the grant.

use std::{collections::HashMap, sync::Arc, time::Duration};

use api::{
    AgentApiService as _, McpServerCredential, McpServerDeleteParams, McpServerInput,
    McpServerPutParams, McpServerStatus, McpServerToolsDiscoverParams,
    McpServerToolsDiscoverResponse, McpToolDiscoveryFailureCode, RemoteMcpApprovalPolicy,
    RemoteMcpExecution, RemoteMcpExposure, VaultApiService as _,
};
use axum::{
    Form, Json, Router,
    extract::State,
    http::{HeaderMap, HeaderValue, StatusCode, header::WWW_AUTHENTICATE},
    response::{IntoResponse, Response},
    routing::post,
};
use credentials::{
    CredentialStatus, CredentialStore as _, HttpOAuthMetadataClient, HttpOAuthTokenClient,
    PrivateNetworkList, SecretStore as _,
};
use serde_json::{Value, json};
use temporal_runtime::{
    DeploymentStores,
    gateway::{
        GatewayAgentApi,
        request_context::{RequestContext, with_request_context},
    },
};
use temporal_workflow::{TemporalConnectionConfig, connect_temporal};
use tokio::sync::Mutex;
use uuid::Uuid;

/// The client id the authorization server issued to the Platform.
const CLIENT_ID: &str = "lightspeed-live-client";

/// An authorization server's token endpoint and the MCP server it protects.
/// Every refresh rotates the refresh token and issues a short-lived access
/// token, so each use inside the refresh margin refreshes again.
#[derive(Default)]
struct OAuthMcpFixtureState {
    resource: String,
    /// Refresh grants answered so far; the latest tokens carry this number.
    issued: usize,
    reject_refresh: bool,
    refresh_forms: Vec<HashMap<String, String>>,
    mcp_authorizations: Vec<String>,
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra and LIGHTSPEED_MCP_PRIVATE_NETWORKS allowing loopback"]
async fn mcp_oauth_live_token_set_is_used_refreshed_and_marked_for_reauth() -> anyhow::Result<()> {
    let _ = dotenvy::dotenv();
    let client = connect_temporal(&TemporalConnectionConfig::from_env()?).await?;
    let universe_id = Uuid::new_v4();
    let store = DeploymentStores::from_env().await?.store_for(universe_id);
    store.ensure_universe().await?;
    let (fixture, endpoint, fixture_task) = start_oauth_mcp_fixture().await?;
    let token_endpoint = endpoint.replace("/mcp", "/token");

    // The fixture is a loopback HTTP server, reachable only because the
    // private-network list names it; the suite sets the list for the refresh
    // client itself so it does not depend on the caller's environment.
    let token_client = Arc::new(HttpOAuthTokenClient::new_with_mcp_http(Arc::new(
        HttpOAuthMetadataClient::with_private_networks(PrivateNetworkList::parse(
            "localhost,127.0.0.1,::1",
        )?),
    ))?);
    let api = GatewayAgentApi::builder(client, store.clone())
        .with_oauth_token_client(token_client)
        .build();
    let suffix = Uuid::new_v4().simple().to_string();
    let credential_id = format!("cred_oauth_{suffix}");
    let server_id = format!("oauth_{suffix}");

    let outcome = with_request_context(
        RequestContext::local(api::AccessScope::Universe { universe_id }),
        async {
            // The token set as the Platform hands it over after a sign-in:
            // an access token inside the refresh margin, so its first use
            // refreshes.
            let now_ms = i64::try_from(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)?
                    .as_millis(),
            )?;
            let created = api
                .create_credential(serde_json::from_value(json!({
                    "vault": universe_id.to_string(),
                    "credentialId": credential_id,
                    "providerId": format!("mcp:{server_id}"),
                    "secret": "access-0",
                    "scopes": ["tools.read"],
                    "audience": endpoint,
                    "expiresAtMs": now_ms + 30_000,
                    "displayName": "OAuth live",
                    "oauth": {
                        "kind": "mcp",
                        "refreshToken": "refresh-0",
                        "tokenEndpoint": token_endpoint,
                        "authorizationEndpoint": endpoint.replace("/mcp", "/authorize"),
                        "clientId": CLIENT_ID,
                        "scopesSupported": ["tools.read", "offline_access"]
                    }
                }))?)
                .await?
                .credential;
            anyhow::ensure!(
                created.provider_kind == api::CredentialProviderKind::McpOAuth
                    && created.has_secret
                    && created.has_refresh_token
                    && created.status == api::CredentialStatus::Active,
                "unexpected token-set credential: {created:?}"
            );

            api.put_mcp_server(McpServerPutParams {
                server: McpServerInput {
                    server_id: server_id.clone(),
                    display_name: Some("OAuth live".to_owned()),
                    server_url: endpoint.clone(),
                    default_server_label: "oauth_live".to_owned(),
                    description: None,
                    allowed_tools: None,
                    execution: RemoteMcpExecution::Runtime,
                    exposure: RemoteMcpExposure::Inject,
                    approval: RemoteMcpApprovalPolicy::Never,
                    defer_loading: None,
                    allow_private_network: true,
                    auth_policy: api::McpServerAuthPolicy::RequiredOAuth {
                        resource: endpoint.clone(),
                        scopes_default: vec!["tools.read".to_owned()],
                        protected_resource_metadata_url: None,
                        authorization_server: None,
                    },
                    credential: Some(McpServerCredential::Credential {
                        credential_id: credential_id.clone(),
                        vault: None,
                    }),
                    headers: Default::default(),
                    status: McpServerStatus::Active,
                },
                expected_revision: None,
            })
            .await?;

            // The first use refreshes: the MCP server only accepts a
            // refreshed token, and the refresh is bound to its resource.
            let tools = discover(&api, &server_id).await?;
            anyhow::ensure!(tools == ["lookup"], "unexpected tools: {tools:?}");
            {
                let fixture = fixture.lock().await;
                anyhow::ensure!(fixture.issued == 1, "one refresh: {}", fixture.issued);
                let form = &fixture.refresh_forms[0];
                anyhow::ensure!(
                    form.get("grant_type").map(String::as_str) == Some("refresh_token")
                        && form.get("refresh_token").map(String::as_str) == Some("refresh-0")
                        && form.get("resource") == Some(&endpoint)
                        && form.get("client_id").map(String::as_str) == Some(CLIENT_ID),
                    "unexpected refresh request: {form:?}"
                );
                anyhow::ensure!(
                    fixture.mcp_authorizations.last().map(String::as_str)
                        == Some("Bearer access-1"),
                    "the MCP server saw {:?}",
                    fixture.mcp_authorizations
                );
            }
            let stored = store
                .read_credential(&credentials::CredentialId::new(&credential_id))
                .await?;
            let refresh_secret = stored
                .refresh_token_secret
                .clone()
                .ok_or_else(|| anyhow::anyhow!("the refresh token is kept"))?;
            anyhow::ensure!(
                store.read_secret(&refresh_secret).await?.1.expose() == "refresh-1",
                "the rotated refresh token is persisted"
            );

            // The next use refreshes with the rotated token. Discovery of one
            // server is rate-limited to one attempt every two seconds.
            tokio::time::sleep(Duration::from_millis(2_100)).await;
            discover(&api, &server_id).await?;
            {
                let fixture = fixture.lock().await;
                anyhow::ensure!(fixture.issued == 2, "two refreshes: {}", fixture.issued);
                anyhow::ensure!(
                    fixture.refresh_forms[1]
                        .get("refresh_token")
                        .map(String::as_str)
                        == Some("refresh-1"),
                    "the second refresh sends the rotated token: {:?}",
                    fixture.refresh_forms[1]
                );
            }

            // A rejected grant marks the credential for reconnection, and
            // nothing reaches the MCP server.
            fixture.lock().await.reject_refresh = true;
            let calls_before = fixture.lock().await.mcp_authorizations.len();
            tokio::time::sleep(Duration::from_millis(2_100)).await;
            let rejected = api
                .discover_mcp_server_tools(McpServerToolsDiscoverParams {
                    server_id: server_id.clone(),
                })
                .await?;
            anyhow::ensure!(
                matches!(
                    rejected,
                    McpServerToolsDiscoverResponse::Failure {
                        code: McpToolDiscoveryFailureCode::CredentialNeedsReauth,
                        ..
                    }
                ),
                "discovery after a rejected grant: {rejected:?}"
            );
            anyhow::ensure!(
                fixture.lock().await.mcp_authorizations.len() == calls_before,
                "nothing is sent with a rejected grant"
            );
            let read = api
                .read_credential(api::CredentialReadParams {
                    vault: universe_id.to_string(),
                    credential_id: credential_id.clone(),
                })
                .await?
                .credential;
            anyhow::ensure!(
                read.status == api::CredentialStatus::NeedsReauth,
                "unexpected status: {:?}",
                read.status
            );
            anyhow::ensure!(
                store
                    .read_credential(&credentials::CredentialId::new(&credential_id))
                    .await?
                    .status
                    == CredentialStatus::NeedsReauth
            );
            Ok(())
        },
    )
    .await;

    // Deleting the server revokes its sign-in and drops the renewal settings.
    let removed = with_request_context(
        RequestContext::local(api::AccessScope::Universe { universe_id }),
        api.delete_mcp_server(McpServerDeleteParams {
            server_id: server_id.clone(),
        }),
    )
    .await;
    fixture_task.abort();
    outcome?;
    removed?;
    anyhow::ensure!(
        store
            .read_credential(&credentials::CredentialId::new(&credential_id))
            .await?
            .status
            == CredentialStatus::Revoked,
        "a deleted server's sign-in is revoked"
    );
    anyhow::ensure!(
        credentials::OAuthClientStore::read_oauth_client(
            store.as_ref(),
            &credentials::OAuthClientId::new(&credential_id),
        )
        .await
        .is_err(),
        "a deleted server's renewal settings are gone"
    );
    Ok(())
}

/// Sign-ins made before token sets carried their own renewal settings may
/// share one client row across servers. Deleting one of those servers revokes
/// its credential but keeps the shared row and its secret, so the other
/// credential can still refresh.
#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra"]
async fn mcp_oauth_live_server_delete_keeps_shared_renewal_settings() -> anyhow::Result<()> {
    let _ = dotenvy::dotenv();
    let client = connect_temporal(&TemporalConnectionConfig::from_env()?).await?;
    let universe_id = Uuid::new_v4();
    let store = DeploymentStores::from_env().await?.store_for(universe_id);
    store.ensure_universe().await?;
    let api = GatewayAgentApi::builder(client, store.clone()).build();
    let suffix = Uuid::new_v4().simple().to_string();
    let shared_client = credentials::OAuthClientId::new(format!("crm_{suffix}"));
    let client_secret = credentials::SecretId::new(format!("authsec_client_{suffix}"));
    let resource = "https://crm.example.com/mcp";

    store
        .put_secret(credentials::PutSecretRecord {
            secret_id: client_secret.clone(),
            secret_kind: credentials::SECRET_KIND_OAUTH_CLIENT_SECRET.into(),
            value: credentials::SecretValue::new("client-secret"),
            created_at_ms: 1,
        })
        .await?;
    credentials::OAuthClientStore::create_oauth_client(
        store.as_ref(),
        credentials::CreateOAuthClientRecord {
            client_id: shared_client.clone(),
            provider_id: "crm".into(),
            provider_kind: credentials::CredentialProviderKind::McpOAuth,
            display_name: None,
            authorization_endpoint: "https://as.example.com/authorize".into(),
            token_endpoint: "https://as.example.com/token".into(),
            remote_client_id: "lightspeed".into(),
            client_secret: Some(client_secret.clone()),
            token_endpoint_auth_method: credentials::TokenEndpointAuthMethod::ClientSecretBasic,
            scopes_default: Vec::new(),
            audience: Some(resource.into()),
            authorization_server_issuer: None,
            authorization_response_iss_parameter_supported: false,
            authorization_server_scopes_supported: Vec::new(),
            created_at_ms: 1,
        },
    )
    .await?;

    let servers = [format!("crm_a_{suffix}"), format!("crm_b_{suffix}")];
    let outcome = with_request_context(
        RequestContext::local(api::AccessScope::Universe { universe_id }),
        async {
            for server_id in &servers {
                let credential_id = format!("cred_{server_id}");
                let access_secret = credentials::SecretId::new(format!("authsec_{server_id}"));
                store
                    .put_secret(credentials::PutSecretRecord {
                        secret_id: access_secret.clone(),
                        secret_kind: credentials::SECRET_KIND_OAUTH_ACCESS_TOKEN.into(),
                        value: credentials::SecretValue::new("access"),
                        created_at_ms: 1,
                    })
                    .await?;
                store
                    .create_credential(credentials::CreateCredentialRecord {
                        credential_id: credentials::CredentialId::new(&credential_id),
                        provider_id: format!("mcp:{server_id}"),
                        provider_kind: credentials::CredentialProviderKind::McpOAuth,
                        exposure: credentials::CredentialExposure::Brokered,
                        created_by: api::Attribution::Local,
                        display_name: None,
                        subject_hint: None,
                        scopes: Vec::new(),
                        audience: Some(resource.into()),
                        access_token_secret: Some(access_secret),
                        refresh_token_secret: None,
                        oauth_client: Some(shared_client.clone()),
                        expires_at_ms: None,
                        status: CredentialStatus::Active,
                        metadata: json!({}),
                        created_at_ms: 1,
                    })
                    .await?;
                api.put_mcp_server(McpServerPutParams {
                    server: McpServerInput {
                        server_id: server_id.clone(),
                        display_name: None,
                        server_url: resource.to_owned(),
                        default_server_label: "crm".to_owned(),
                        description: None,
                        allowed_tools: None,
                        execution: RemoteMcpExecution::Runtime,
                        exposure: RemoteMcpExposure::Inject,
                        approval: RemoteMcpApprovalPolicy::Never,
                        defer_loading: None,
                        allow_private_network: false,
                        auth_policy: api::McpServerAuthPolicy::RequiredOAuth {
                            resource: resource.to_owned(),
                            scopes_default: Vec::new(),
                            protected_resource_metadata_url: None,
                            authorization_server: None,
                        },
                        credential: Some(McpServerCredential::Credential {
                            credential_id,
                            vault: None,
                        }),
                        headers: Default::default(),
                        status: McpServerStatus::Active,
                    },
                    expected_revision: None,
                })
                .await?;
            }
            api.delete_mcp_server(McpServerDeleteParams {
                server_id: servers[0].clone(),
            })
            .await?;
            anyhow::Ok(())
        },
    )
    .await;
    outcome?;

    let credential_status = |server_id: &str| {
        let store = store.clone();
        let credential_id = credentials::CredentialId::new(format!("cred_{server_id}"));
        async move { anyhow::Ok(store.read_credential(&credential_id).await?.status) }
    };
    anyhow::ensure!(
        credential_status(&servers[0]).await? == CredentialStatus::Revoked,
        "the deleted server's sign-in is revoked"
    );
    anyhow::ensure!(
        credential_status(&servers[1]).await? == CredentialStatus::Active,
        "the other server's sign-in stays active"
    );
    let kept =
        credentials::OAuthClientStore::read_oauth_client(store.as_ref(), &shared_client).await?;
    anyhow::ensure!(
        kept.client_secret.as_ref() == Some(&client_secret),
        "the shared renewal settings stay"
    );
    anyhow::ensure!(
        store.read_secret(&client_secret).await?.1.expose() == "client-secret",
        "the shared client secret stays"
    );
    Ok(())
}

async fn discover(api: &GatewayAgentApi, server_id: &str) -> anyhow::Result<Vec<String>> {
    match api
        .discover_mcp_server_tools(McpServerToolsDiscoverParams {
            server_id: server_id.to_owned(),
        })
        .await?
    {
        McpServerToolsDiscoverResponse::Success { tools } => {
            Ok(tools.into_iter().map(|tool| tool.name).collect())
        }
        McpServerToolsDiscoverResponse::Failure { code, message, .. } => {
            anyhow::bail!("MCP discovery failed with {code:?}: {message}")
        }
    }
}

async fn start_oauth_mcp_fixture() -> anyhow::Result<(
    Arc<Mutex<OAuthMcpFixtureState>>,
    String,
    tokio::task::JoinHandle<()>,
)> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let resource = format!("http://{}/mcp", listener.local_addr()?);
    let state = Arc::new(Mutex::new(OAuthMcpFixtureState {
        resource: resource.clone(),
        ..OAuthMcpFixtureState::default()
    }));
    let app = Router::new()
        .route("/token", post(token_endpoint))
        .route("/mcp", post(mcp_endpoint).delete(mcp_shutdown))
        .with_state(state.clone());
    let task = tokio::spawn(async move {
        axum::serve(listener, app)
            .await
            .expect("serve OAuth/MCP fixture");
    });
    Ok((state, resource, task))
}

async fn token_endpoint(
    State(state): State<Arc<Mutex<OAuthMcpFixtureState>>>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let mut state = state.lock().await;
    state.refresh_forms.push(form.clone());
    if form.get("resource") != Some(&state.resource)
        || form.get("client_id").map(String::as_str) != Some(CLIENT_ID)
    {
        return oauth_error("invalid_target");
    }
    if form.get("grant_type").map(String::as_str) != Some("refresh_token") {
        return oauth_error("unsupported_grant_type");
    }
    let current = format!("refresh-{}", state.issued);
    if state.reject_refresh || form.get("refresh_token") != Some(&current) {
        return oauth_error("invalid_grant");
    }
    state.issued += 1;
    Json(json!({
        "access_token": format!("access-{}", state.issued),
        "token_type": "Bearer",
        // Inside the refresh margin: the next use refreshes again.
        "expires_in": 30,
        "refresh_token": format!("refresh-{}", state.issued),
        "scope": "tools.read"
    }))
    .into_response()
}

fn oauth_error(error: &str) -> Response {
    (StatusCode::BAD_REQUEST, Json(json!({"error": error}))).into_response()
}

async fn mcp_endpoint(
    State(state): State<Arc<Mutex<OAuthMcpFixtureState>>>,
    headers: HeaderMap,
    Json(request): Json<Value>,
) -> Response {
    let mut state = state.lock().await;
    let authorization = headers
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    state.mcp_authorizations.push(authorization.clone());
    // Only the latest refreshed token is accepted, never the handed-over one.
    if state.issued == 0 || authorization != format!("Bearer access-{}", state.issued) {
        let mut response = StatusCode::UNAUTHORIZED.into_response();
        response.headers_mut().insert(
            WWW_AUTHENTICATE,
            HeaderValue::from_static("Bearer error=\"invalid_token\""),
        );
        return response;
    }
    let id = request.get("id").cloned().unwrap_or(Value::Null);
    match request.get("method").and_then(Value::as_str) {
        Some("initialize") => Json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "protocolVersion": "2025-11-25",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "oauth-live", "version": "1"}
            }
        }))
        .into_response(),
        Some("notifications/initialized") => StatusCode::ACCEPTED.into_response(),
        Some("tools/list") => Json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "tools": [{
                    "name": "lookup",
                    "description": "OAuth-protected lookup",
                    "inputSchema": {"type": "object"}
                }]
            }
        }))
        .into_response(),
        _ => StatusCode::BAD_REQUEST.into_response(),
    }
}

async fn mcp_shutdown() -> StatusCode {
    StatusCode::NO_CONTENT
}
