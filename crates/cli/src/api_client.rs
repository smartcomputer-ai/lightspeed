use api::{
    AgentApiError, AgentApiErrorKind, AvailableEnvironmentProviderListParams,
    AvailableEnvironmentProviderListResponse, BlobHasParams, BlobHasResponse, BlobPutParams,
    BlobPutResponse, BlobReadParams, CredentialListParams, CredentialListResponse,
    CredentialProviderCreateParams, CredentialProviderCreateResponse,
    CredentialProviderDeleteParams, CredentialProviderDeleteResponse, CredentialProviderListParams,
    CredentialProviderListResponse, CredentialProviderReadParams, CredentialProviderReadResponse,
    CredentialReadParams, CredentialReadResponse, CredentialRevokeParams, CredentialRevokeResponse,
    EnvironmentCloseParams, EnvironmentCloseResponse, EnvironmentCredentialBindParams,
    EnvironmentCredentialBindResponse, EnvironmentCredentialListParams,
    EnvironmentCredentialListResponse, EnvironmentCredentialUnbindParams,
    EnvironmentCredentialUnbindResponse, EnvironmentListParams, EnvironmentListResponse,
    EnvironmentPowerPutParams, EnvironmentPowerPutResponse, EnvironmentReadParams,
    EnvironmentReadResponse, InteractionsRespondParams, InteractionsRespondResponse,
    METHOD_BLOBS_HAS, METHOD_BLOBS_PUT, METHOD_BLOBS_READ, METHOD_BLOBS_UPLOAD,
    METHOD_CREDENTIALS_LIST, METHOD_CREDENTIALS_READ, METHOD_CREDENTIALS_REVOKE,
    METHOD_ENVIRONMENTS_CLOSE, METHOD_ENVIRONMENTS_CREDENTIALS_BIND,
    METHOD_ENVIRONMENTS_CREDENTIALS_LIST, METHOD_ENVIRONMENTS_CREDENTIALS_UNBIND,
    METHOD_ENVIRONMENTS_LIST, METHOD_ENVIRONMENTS_POWER_PUT, METHOD_ENVIRONMENTS_PROVIDERS_LIST,
    METHOD_ENVIRONMENTS_READ, METHOD_MCP_SERVERS_DELETE, METHOD_MCP_SERVERS_LIST,
    METHOD_MCP_SERVERS_PUT, METHOD_MCP_SERVERS_READ, METHOD_MODELS_LIST, METHOD_PROFILES_DELETE,
    METHOD_PROFILES_LIST, METHOD_PROFILES_PUT, METHOD_PROFILES_READ, METHOD_PROVIDERS_CREATE,
    METHOD_PROVIDERS_DELETE, METHOD_PROVIDERS_INSTALLATIONS_CONNECT,
    METHOD_PROVIDERS_INSTALLATIONS_LIST, METHOD_PROVIDERS_LIST, METHOD_PROVIDERS_READ,
    METHOD_SESSION_CONFIG_PUT, METHOD_SESSION_EVENTS_READ, METHOD_SESSION_INTERACTIONS_RESPOND,
    METHOD_SESSION_LIST, METHOD_SESSION_PROFILES_APPLY, METHOD_SESSION_READ,
    METHOD_SESSION_RUNS_CANCEL, METHOD_SESSION_RUNS_READ, METHOD_SESSION_RUNS_START,
    METHOD_SESSION_RUNS_STEER, METHOD_SESSION_SKILLS_LIST, METHOD_SESSION_START,
    METHOD_VFS_SNAPSHOTS_COMMIT, METHOD_VFS_SNAPSHOTS_READ, METHOD_VFS_WORKSPACES_CREATE,
    METHOD_VFS_WORKSPACES_DELETE, METHOD_VFS_WORKSPACES_LIST, METHOD_VFS_WORKSPACES_READ,
    METHOD_VFS_WORKSPACES_UPDATE, McpServerDeleteParams, McpServerDeleteResponse,
    McpServerListParams, McpServerListResponse, McpServerPutParams, McpServerPutResponse,
    McpServerReadParams, McpServerReadResponse, ModelListParams, ModelListResponse,
    ProfileApplyParams, ProfileApplyResponse, ProfileDeleteParams, ProfileDeleteResponse,
    ProfileListParams, ProfileListResponse, ProfilePutParams, ProfilePutResponse,
    ProfileReadParams, ProfileReadResponse, ProviderInstallationConnectParams,
    ProviderInstallationConnectResponse, ProviderInstallationListParams,
    ProviderInstallationListResponse, RunCancelParams, RunCancelResponse, RunReadParams,
    RunReadResponse, RunStartParams, RunStartResponse, RunSteerParams, RunSteerResponse,
    SessionConfigPutParams, SessionConfigPutResponse, SessionEventsReadParams,
    SessionEventsReadResponse, SessionListParams, SessionListResponse, SessionReadParams,
    SessionReadResponse, SessionStartParams, SessionStartResponse, SkillListParams,
    SkillListResponse, VfsSnapshotCommitParams, VfsSnapshotCommitResponse, VfsSnapshotReadParams,
    VfsSnapshotReadResponse, VfsWorkspaceCreateParams, VfsWorkspaceCreateResponse,
    VfsWorkspaceDeleteParams, VfsWorkspaceDeleteResponse, VfsWorkspaceListParams,
    VfsWorkspaceListResponse, VfsWorkspaceReadParams, VfsWorkspaceReadResponse,
    VfsWorkspaceUpdateParams, VfsWorkspaceUpdateResponse,
};
use serde::{Serialize, de::DeserializeOwned};

pub(crate) struct HttpAgentApi {
    client: reqwest::Client,
    connection: crate::connection::ResolvedConnection,
    /// A shared vault, by UUID or handle, that credential requests address
    /// instead of the selected universe's own vault.
    vault: Option<String>,
    /// The id of the selected universe's own vault, once read.
    own_vault: tokio::sync::OnceCell<String>,
}

impl HttpAgentApi {
    /// Build a command client from the connection already resolved by the CLI.
    pub(crate) fn from_active() -> Self {
        Self::with_connection(crate::connection::active().clone())
    }

    pub(crate) fn with_connection(connection: crate::connection::ResolvedConnection) -> Self {
        Self {
            client: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(std::time::Duration::from_secs(10))
                .build()
                .expect("HTTP client"),
            connection,
            vault: None,
            own_vault: tokio::sync::OnceCell::new(),
        }
    }

    /// Address the vault requests of this client at a shared vault, by UUID
    /// or handle, instead of the selected universe's own vault. Deployment
    /// methods are unaffected; universe methods are refused before they are
    /// sent. `None` keeps the universe's own vault.
    pub(crate) fn in_vault(mut self, vault: Option<String>) -> Self {
        self.vault = vault;
        self
    }

    /// The vault this client's vault requests address: the shared vault it
    /// was given, or else the selected universe's own vault, whose id is the
    /// universe's. A universe selected by handle has its id read once from
    /// its vault list, which needs only read access to the universe.
    pub(crate) async fn vault(&self) -> Result<String, AgentApiError> {
        if let Some(vault) = &self.vault {
            return Ok(vault.clone());
        }
        let universe = self.connection.active_universe().ok_or_else(|| {
            AgentApiError::invalid_request(
                "no universe selected: select one, or pass --vault for a shared vault",
            )
        })?;
        if let Ok(universe_id) = uuid::Uuid::parse_str(&universe) {
            return Ok(universe_id.to_string());
        }
        self.own_vault
            .get_or_try_init(|| async {
                // Sent directly: `vaults/list` is a universe method, so it
                // needs no vault of its own.
                let parts = api::http_request(
                    api::METHOD_VAULTS_LIST,
                    Some(&universe),
                    serde_json::json!({}),
                )?;
                let headers = self
                    .connection
                    .headers(api::METHOD_VAULTS_LIST)
                    .map_err(into_api_error)?;
                let listed: api::UniverseVaultListResponse = self
                    .send_parts(parts, headers)
                    .await
                    .map_err(into_api_error)?
                    .json()
                    .await
                    .map_err(|_| AgentApiError::internal("invalid API response"))?;
                listed
                    .vaults
                    .into_iter()
                    .find(|vault| vault.own)
                    .map(|vault| vault.vault_id)
                    .ok_or_else(|| {
                        AgentApiError::internal("the universe's vault list has no own vault")
                    })
            })
            .await
            .cloned()
    }

    /// The connection this client sends requests over.
    pub(crate) fn connection(&self) -> &crate::connection::ResolvedConnection {
        &self.connection
    }

    pub(crate) async fn open_or_start_session(
        &self,
        params: SessionStartParams,
    ) -> Result<SessionStartResponse, AgentApiError> {
        match self.start_session(params.clone()).await {
            Ok(outcome) => Ok(outcome),
            Err(error)
                if matches!(error.kind, AgentApiErrorKind::Conflict)
                    && params.engine.is_none()
                    && params.session_id.is_some() =>
            {
                self.read_session(SessionReadParams {
                    session_id: params.session_id.expect("checked session id present"),
                    run_limit: None,
                })
                .await
                .map(|response| SessionStartResponse {
                    session: api::SessionMutationView {
                        id: response.session.id,
                        lifecycle_status: response.session.lifecycle_status,
                        activity: response.session.activity,
                        head_cursor: None,
                        config_revision: response.session.config_revision,
                        context_revision: response.session.active_context.revision,
                    },
                })
            }
            Err(error) => Err(error),
        }
    }

    pub(crate) async fn start_session(
        &self,
        params: SessionStartParams,
    ) -> Result<SessionStartResponse, AgentApiError> {
        self.request(METHOD_SESSION_START, params).await
    }

    pub(crate) async fn list_environment_agents(
        &self,
        params: api::EnvironmentAgentListParams,
    ) -> Result<api::EnvironmentAgentListResponse, AgentApiError> {
        self.request(api::METHOD_ENVIRONMENTS_AGENTS_LIST, params)
            .await
    }

    pub(crate) async fn read_profile(
        &self,
        params: ProfileReadParams,
    ) -> Result<ProfileReadResponse, AgentApiError> {
        self.request(METHOD_PROFILES_READ, params).await
    }

    pub(crate) async fn list_profiles(
        &self,
        params: ProfileListParams,
    ) -> Result<ProfileListResponse, AgentApiError> {
        self.request(METHOD_PROFILES_LIST, params).await
    }

    pub(crate) async fn put_profile(
        &self,
        params: ProfilePutParams,
    ) -> Result<ProfilePutResponse, AgentApiError> {
        self.request(METHOD_PROFILES_PUT, params).await
    }

    pub(crate) async fn delete_profile(
        &self,
        params: ProfileDeleteParams,
    ) -> Result<ProfileDeleteResponse, AgentApiError> {
        self.request(METHOD_PROFILES_DELETE, params).await
    }

    pub(crate) async fn apply_profile(
        &self,
        params: ProfileApplyParams,
    ) -> Result<ProfileApplyResponse, AgentApiError> {
        self.request(METHOD_SESSION_PROFILES_APPLY, params).await
    }

    pub(crate) async fn read_session(
        &self,
        params: SessionReadParams,
    ) -> Result<SessionReadResponse, AgentApiError> {
        self.request(METHOD_SESSION_READ, params).await
    }

    pub(crate) async fn replace_context(
        &self,
        params: api::ContextReplaceParams,
    ) -> Result<api::ContextReplaceResponse, AgentApiError> {
        self.request(api::METHOD_SESSION_CONTEXT_REPLACE, params)
            .await
    }

    pub(crate) async fn read_run(
        &self,
        params: RunReadParams,
    ) -> Result<RunReadResponse, AgentApiError> {
        self.request(METHOD_SESSION_RUNS_READ, params).await
    }

    pub(crate) async fn list_sessions(
        &self,
        params: SessionListParams,
    ) -> Result<SessionListResponse, AgentApiError> {
        self.request(METHOD_SESSION_LIST, params).await
    }

    pub(crate) async fn put_session_metadata(
        &self,
        params: api::SessionMetadataPutParams,
    ) -> Result<api::SessionMetadataPutResponse, AgentApiError> {
        self.request(api::METHOD_SESSION_METADATA_PUT, params).await
    }

    pub(crate) async fn put_session_retention(
        &self,
        params: api::SessionRetentionPutParams,
    ) -> Result<api::SessionRetentionPutResponse, AgentApiError> {
        self.request(api::METHOD_SESSION_RETENTION_PUT, params)
            .await
    }

    pub(crate) async fn restart_session(
        &self,
        params: api::SessionRestartParams,
    ) -> Result<api::SessionRestartResponse, AgentApiError> {
        self.request(api::METHOD_SESSION_RESTART, params).await
    }

    pub(crate) async fn close_session(
        &self,
        params: api::SessionCloseParams,
    ) -> Result<api::SessionCloseResponse, AgentApiError> {
        self.request(api::METHOD_SESSION_CLOSE, params).await
    }

    pub(crate) async fn delete_session(
        &self,
        params: api::SessionDeleteParams,
    ) -> Result<api::SessionDeleteResponse, AgentApiError> {
        self.request(api::METHOD_SESSION_DELETE, params).await
    }

    pub(crate) async fn read_session_events(
        &self,
        params: SessionEventsReadParams,
    ) -> Result<SessionEventsReadResponse, AgentApiError> {
        self.request(METHOD_SESSION_EVENTS_READ, params).await
    }

    pub(crate) async fn start_run(
        &self,
        params: RunStartParams,
    ) -> Result<RunStartResponse, AgentApiError> {
        self.request(METHOD_SESSION_RUNS_START, params).await
    }

    pub(crate) async fn cancel_run(
        &self,
        params: RunCancelParams,
    ) -> Result<RunCancelResponse, AgentApiError> {
        self.request(METHOD_SESSION_RUNS_CANCEL, params).await
    }

    pub(crate) async fn respond_interactions(
        &self,
        params: InteractionsRespondParams,
    ) -> Result<InteractionsRespondResponse, AgentApiError> {
        self.request(METHOD_SESSION_INTERACTIONS_RESPOND, params)
            .await
    }

    pub(crate) async fn steer_run(
        &self,
        params: RunSteerParams,
    ) -> Result<RunSteerResponse, AgentApiError> {
        self.request(METHOD_SESSION_RUNS_STEER, params).await
    }

    pub(crate) async fn list_skills(
        &self,
        params: SkillListParams,
    ) -> Result<SkillListResponse, AgentApiError> {
        self.request(METHOD_SESSION_SKILLS_LIST, params).await
    }

    pub(crate) async fn list_models(
        &self,
        params: ModelListParams,
    ) -> Result<ModelListResponse, AgentApiError> {
        self.request(METHOD_MODELS_LIST, params).await
    }

    pub(crate) async fn put_blobs(
        &self,
        params: BlobPutParams,
    ) -> Result<BlobPutResponse, AgentApiError> {
        self.request(METHOD_BLOBS_PUT, params).await
    }

    pub(crate) async fn has_blobs(
        &self,
        params: BlobHasParams,
    ) -> Result<BlobHasResponse, AgentApiError> {
        self.request(METHOD_BLOBS_HAS, params).await
    }

    /// Stream one blob from disk through `blobs/upload`. The Runtime verifies the
    /// length and digest against `blob_ref` before publishing it.
    pub(crate) async fn upload_blob(
        &self,
        blob_ref: &str,
        body: reqwest::Body,
        size_bytes: u64,
    ) -> Result<api::BlobPutResult, AgentApiError> {
        let result: anyhow::Result<api::BlobPutResult> = async {
            let parts = api::http_request(
                METHOD_BLOBS_UPLOAD,
                self.connection.universe.as_deref(),
                serde_json::to_value(api::BlobUploadParams {
                    blob_ref: blob_ref.to_owned(),
                })?,
            )?;
            let mut headers = self.connection.headers(METHOD_BLOBS_UPLOAD)?;
            headers.insert(
                reqwest::header::CONTENT_TYPE,
                reqwest::header::HeaderValue::from_static("application/octet-stream"),
            );
            headers.insert(reqwest::header::CONTENT_LENGTH, size_bytes.into());
            let response = self
                .send_parts_with(parts, headers, RequestBody::Binary(body))
                .await?;
            response
                .json::<api::BlobPutResult>()
                .await
                .map_err(|_| AgentApiError::internal("invalid API response").into())
        }
        .await;
        result.map_err(into_api_error)
    }

    /// Open a blob download, asking for the bytes from `offset` on when it is
    /// not zero. [`BlobDownload::offset`] says where the body really starts: a
    /// Runtime without range support answers with the whole blob.
    pub(crate) async fn open_blob(
        &self,
        params: BlobReadParams,
        offset: u64,
    ) -> Result<BlobDownload, AgentApiError> {
        let result: anyhow::Result<BlobDownload> = async {
            let parts = api::http_request(
                METHOD_BLOBS_READ,
                self.connection.universe.as_deref(),
                serde_json::to_value(params)?,
            )?;
            let mut headers = self.connection.headers(METHOD_BLOBS_READ)?;
            if offset > 0 {
                headers.insert(
                    reqwest::header::RANGE,
                    reqwest::header::HeaderValue::from_str(&format!("bytes={offset}-"))?,
                );
            }
            let response = self
                .send_parts_with(parts, headers, RequestBody::None)
                .await?;
            let start = if response.status() == reqwest::StatusCode::PARTIAL_CONTENT {
                content_range_start(response.headers())
                    .ok_or_else(|| AgentApiError::internal("invalid Content-Range"))?
            } else {
                0
            };
            Ok(BlobDownload {
                offset: start,
                response,
            })
        }
        .await;
        result.map_err(into_api_error)
    }

    pub(crate) async fn commit_vfs_snapshot(
        &self,
        params: VfsSnapshotCommitParams,
    ) -> Result<VfsSnapshotCommitResponse, AgentApiError> {
        self.request(METHOD_VFS_SNAPSHOTS_COMMIT, params).await
    }

    pub(crate) async fn read_vfs_snapshot(
        &self,
        params: VfsSnapshotReadParams,
    ) -> Result<VfsSnapshotReadResponse, AgentApiError> {
        self.request(METHOD_VFS_SNAPSHOTS_READ, params).await
    }

    pub(crate) async fn create_vfs_workspace(
        &self,
        params: VfsWorkspaceCreateParams,
    ) -> Result<VfsWorkspaceCreateResponse, AgentApiError> {
        self.request(METHOD_VFS_WORKSPACES_CREATE, params).await
    }

    pub(crate) async fn read_vfs_workspace(
        &self,
        params: VfsWorkspaceReadParams,
    ) -> Result<VfsWorkspaceReadResponse, AgentApiError> {
        self.request(METHOD_VFS_WORKSPACES_READ, params).await
    }

    pub(crate) async fn list_vfs_workspaces(
        &self,
        params: VfsWorkspaceListParams,
    ) -> Result<VfsWorkspaceListResponse, AgentApiError> {
        self.request(METHOD_VFS_WORKSPACES_LIST, params).await
    }

    pub(crate) async fn update_vfs_workspace(
        &self,
        params: VfsWorkspaceUpdateParams,
    ) -> Result<VfsWorkspaceUpdateResponse, AgentApiError> {
        self.request(METHOD_VFS_WORKSPACES_UPDATE, params).await
    }

    pub(crate) async fn delete_vfs_workspace(
        &self,
        params: VfsWorkspaceDeleteParams,
    ) -> Result<VfsWorkspaceDeleteResponse, AgentApiError> {
        self.request(METHOD_VFS_WORKSPACES_DELETE, params).await
    }

    pub(crate) async fn put_mcp_server(
        &self,
        params: McpServerPutParams,
    ) -> Result<McpServerPutResponse, AgentApiError> {
        self.request(METHOD_MCP_SERVERS_PUT, params).await
    }

    pub(crate) async fn list_mcp_servers(
        &self,
        params: McpServerListParams,
    ) -> Result<McpServerListResponse, AgentApiError> {
        self.request(METHOD_MCP_SERVERS_LIST, params).await
    }

    pub(crate) async fn read_mcp_server(
        &self,
        params: McpServerReadParams,
    ) -> Result<McpServerReadResponse, AgentApiError> {
        self.request(METHOD_MCP_SERVERS_READ, params).await
    }

    pub(crate) async fn delete_mcp_server(
        &self,
        params: McpServerDeleteParams,
    ) -> Result<McpServerDeleteResponse, AgentApiError> {
        self.request(METHOD_MCP_SERVERS_DELETE, params).await
    }

    pub(crate) async fn list_credentials(
        &self,
        params: CredentialListParams,
    ) -> Result<CredentialListResponse, AgentApiError> {
        self.request(METHOD_CREDENTIALS_LIST, params).await
    }

    pub(crate) async fn read_credential(
        &self,
        params: CredentialReadParams,
    ) -> Result<CredentialReadResponse, AgentApiError> {
        self.request(METHOD_CREDENTIALS_READ, params).await
    }

    pub(crate) async fn put_credential(
        &self,
        params: api::CredentialPutParams,
    ) -> Result<api::CredentialPutResponse, AgentApiError> {
        self.request(api::METHOD_CREDENTIALS_PUT, params).await
    }

    pub(crate) async fn revoke_credential(
        &self,
        params: CredentialRevokeParams,
    ) -> Result<CredentialRevokeResponse, AgentApiError> {
        self.request(METHOD_CREDENTIALS_REVOKE, params).await
    }

    pub(crate) async fn create_credential_provider(
        &self,
        params: CredentialProviderCreateParams,
    ) -> Result<CredentialProviderCreateResponse, AgentApiError> {
        self.request(METHOD_PROVIDERS_CREATE, params).await
    }

    pub(crate) async fn list_credential_providers(
        &self,
        params: CredentialProviderListParams,
    ) -> Result<CredentialProviderListResponse, AgentApiError> {
        self.request(METHOD_PROVIDERS_LIST, params).await
    }

    pub(crate) async fn read_credential_provider(
        &self,
        params: CredentialProviderReadParams,
    ) -> Result<CredentialProviderReadResponse, AgentApiError> {
        self.request(METHOD_PROVIDERS_READ, params).await
    }

    pub(crate) async fn delete_credential_provider(
        &self,
        params: CredentialProviderDeleteParams,
    ) -> Result<CredentialProviderDeleteResponse, AgentApiError> {
        self.request(METHOD_PROVIDERS_DELETE, params).await
    }

    pub(crate) async fn list_provider_installations(
        &self,
        params: ProviderInstallationListParams,
    ) -> Result<ProviderInstallationListResponse, AgentApiError> {
        self.request(METHOD_PROVIDERS_INSTALLATIONS_LIST, params)
            .await
    }

    pub(crate) async fn connect_provider_installation(
        &self,
        params: ProviderInstallationConnectParams,
    ) -> Result<ProviderInstallationConnectResponse, AgentApiError> {
        self.request(METHOD_PROVIDERS_INSTALLATIONS_CONNECT, params)
            .await
    }

    pub(crate) async fn put_session_config(
        &self,
        params: SessionConfigPutParams,
    ) -> Result<SessionConfigPutResponse, AgentApiError> {
        self.request(METHOD_SESSION_CONFIG_PUT, params).await
    }

    pub(crate) async fn bind_environment_credential(
        &self,
        params: EnvironmentCredentialBindParams,
    ) -> Result<EnvironmentCredentialBindResponse, AgentApiError> {
        self.request(METHOD_ENVIRONMENTS_CREDENTIALS_BIND, params)
            .await
    }

    pub(crate) async fn list_environment_credentials(
        &self,
        params: EnvironmentCredentialListParams,
    ) -> Result<EnvironmentCredentialListResponse, AgentApiError> {
        self.request(METHOD_ENVIRONMENTS_CREDENTIALS_LIST, params)
            .await
    }

    pub(crate) async fn unbind_environment_credential(
        &self,
        params: EnvironmentCredentialUnbindParams,
    ) -> Result<EnvironmentCredentialUnbindResponse, AgentApiError> {
        self.request(METHOD_ENVIRONMENTS_CREDENTIALS_UNBIND, params)
            .await
    }

    pub(crate) async fn list_available_environment_providers(
        &self,
        params: AvailableEnvironmentProviderListParams,
    ) -> Result<AvailableEnvironmentProviderListResponse, AgentApiError> {
        self.request(METHOD_ENVIRONMENTS_PROVIDERS_LIST, params)
            .await
    }

    pub(crate) async fn list_environments(
        &self,
        params: EnvironmentListParams,
    ) -> Result<EnvironmentListResponse, AgentApiError> {
        self.request(METHOD_ENVIRONMENTS_LIST, params).await
    }

    pub(crate) async fn read_environment(
        &self,
        params: EnvironmentReadParams,
    ) -> Result<EnvironmentReadResponse, AgentApiError> {
        self.request(METHOD_ENVIRONMENTS_READ, params).await
    }

    pub(crate) async fn close_environment(
        &self,
        params: EnvironmentCloseParams,
    ) -> Result<EnvironmentCloseResponse, AgentApiError> {
        self.request(METHOD_ENVIRONMENTS_CLOSE, params).await
    }

    pub(crate) async fn put_environment_power(
        &self,
        params: EnvironmentPowerPutParams,
    ) -> Result<EnvironmentPowerPutResponse, AgentApiError> {
        self.request(METHOD_ENVIRONMENTS_POWER_PUT, params).await
    }

    pub(crate) async fn update_environment(
        &self,
        params: api::EnvironmentUpdateParams,
    ) -> Result<api::EnvironmentUpdateResponse, AgentApiError> {
        self.request(api::METHOD_ENVIRONMENTS_UPDATE, params).await
    }

    pub(crate) async fn create_environment_registration_key(
        &self,
        params: api::EnvironmentRegistrationKeyCreateParams,
    ) -> Result<api::EnvironmentRegistrationKeyCreateResponse, AgentApiError> {
        self.request(api::METHOD_ENVIRONMENTS_REGISTRATION_KEYS_CREATE, params)
            .await
    }

    pub(crate) async fn read_environment_registration_key(
        &self,
        params: api::EnvironmentRegistrationKeyReadParams,
    ) -> Result<api::EnvironmentRegistrationKeyReadResponse, AgentApiError> {
        self.request(api::METHOD_ENVIRONMENTS_REGISTRATION_KEYS_READ, params)
            .await
    }

    pub(crate) async fn list_environment_registration_keys(
        &self,
        params: api::EnvironmentRegistrationKeyListParams,
    ) -> Result<api::EnvironmentRegistrationKeyListResponse, AgentApiError> {
        self.request(api::METHOD_ENVIRONMENTS_REGISTRATION_KEYS_LIST, params)
            .await
    }

    pub(crate) async fn update_environment_registration_key(
        &self,
        params: api::EnvironmentRegistrationKeyUpdateParams,
    ) -> Result<api::EnvironmentRegistrationKeyUpdateResponse, AgentApiError> {
        self.request(api::METHOD_ENVIRONMENTS_REGISTRATION_KEYS_UPDATE, params)
            .await
    }

    pub(crate) async fn put_environment_registration_key(
        &self,
        params: api::EnvironmentRegistrationKeyPutParams,
    ) -> Result<api::EnvironmentRegistrationKeyPutResponse, AgentApiError> {
        self.request(api::METHOD_ENVIRONMENTS_REGISTRATION_KEYS_PUT, params)
            .await
    }

    pub(crate) async fn rotate_environment_registration_key(
        &self,
        params: api::EnvironmentRegistrationKeyRotateParams,
    ) -> Result<api::EnvironmentRegistrationKeyRotateResponse, AgentApiError> {
        self.request(api::METHOD_ENVIRONMENTS_REGISTRATION_KEYS_ROTATE, params)
            .await
    }

    pub(crate) async fn revoke_environment_registration_key(
        &self,
        params: api::EnvironmentRegistrationKeyRevokeParams,
    ) -> Result<api::EnvironmentRegistrationKeyRevokeResponse, AgentApiError> {
        self.request(api::METHOD_ENVIRONMENTS_REGISTRATION_KEYS_REVOKE, params)
            .await
    }

    /// Enrollment is the only Platform request that can precede connection discovery.
    pub(crate) async fn enroll(
        &self,
        params: &serde_json::Value,
    ) -> anyhow::Result<serde_json::Value> {
        let parts =
            crate::platform_api::request_parts("platform/organizations/enroll", params.clone())?;
        let response = self
            .send_parts(parts, self.connection.auth_headers()?)
            .await?;
        Ok(response.json().await?)
    }

    /// Native Platform routes are described by its generated catalog; authentication
    /// and response handling share the resource HTTP transport.
    pub(crate) async fn platform_request<P: Serialize, R: DeserializeOwned>(
        &self,
        operation: &str,
        params: P,
    ) -> Result<R, AgentApiError> {
        let result: anyhow::Result<R> = async {
            if !self.connection.is_platform() {
                anyhow::bail!("this command requires a Platform deployment");
            }
            let parts =
                crate::platform_api::request_parts(operation, serde_json::to_value(params)?)?;
            let response = self
                .send_parts(parts, self.connection.auth_headers()?)
                .await?;
            response
                .json::<R>()
                .await
                .map_err(|_| anyhow::anyhow!("invalid Platform API response"))
        }
        .await;
        result.map_err(|error| match error.downcast::<AgentApiError>() {
            Ok(error) => error,
            Err(error) => AgentApiError::internal(error.to_string()),
        })
    }

    pub(crate) async fn call_platform(
        &self,
        operation: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value, AgentApiError> {
        self.platform_request(operation, params).await
    }

    pub(crate) async fn request<P, R>(&self, method: &str, params: P) -> Result<R, AgentApiError>
    where
        P: Serialize,
        R: DeserializeOwned,
    {
        self.request_connection(method, params)
            .await
            .map_err(|error| match error.downcast::<AgentApiError>() {
                Ok(error) => error,
                Err(error) => AgentApiError::internal(error.to_string()),
            })
    }

    /// Retains typed transport failures for bounded startup retries. Ordinary API
    /// calls still expose the public error contract and are never retried here.
    pub(crate) async fn request_connection<P: Serialize, R: DeserializeOwned>(
        &self,
        method: &str,
        params: P,
    ) -> anyhow::Result<R> {
        let response = self.send(method, serde_json::to_value(params)?).await?;
        response
            .json::<R>()
            .await
            .map_err(|_| AgentApiError::internal("invalid API response").into())
    }

    pub(crate) async fn open_follow(
        &self,
        session_id: &str,
        after: u64,
    ) -> anyhow::Result<reqwest::Response> {
        let response = self
            .send(
                api::METHOD_SESSION_EVENTS_FOLLOW,
                serde_json::json!({"sessionId":session_id,"after":after}),
            )
            .await?;
        anyhow::ensure!(
            response
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| v.starts_with("text/event-stream")),
            "expected a session event stream"
        );
        Ok(response)
    }

    async fn send(
        &self,
        operation: &str,
        params: serde_json::Value,
    ) -> anyhow::Result<reqwest::Response> {
        // Through Platform a shared vault's methods are sent as well: the
        // Platform admits them for a Platform Admin and refuses everyone else.
        refuse_outside_shared_vault(self.vault.as_deref(), operation)?;
        let params = if api::is_vault_method(operation) {
            with_vault(params, || self.vault()).await?
        } else {
            params
        };
        let parts = api::http_request(operation, self.connection.universe.as_deref(), params)?;
        self.send_parts(parts, self.connection.headers(operation)?)
            .await
    }

    async fn send_parts(
        &self,
        parts: api::HttpRequestParts,
        headers: reqwest::header::HeaderMap,
    ) -> anyhow::Result<reqwest::Response> {
        self.send_parts_with(parts, headers, RequestBody::None)
            .await
    }

    async fn send_parts_with(
        &self,
        parts: api::HttpRequestParts,
        headers: reqwest::header::HeaderMap,
        binary: RequestBody,
    ) -> anyhow::Result<reqwest::Response> {
        let endpoint = crate::connection::endpoint_with_policy(
            &self.connection.endpoint,
            self.connection.allow_insecure_http,
        )?;
        let base = endpoint.trim_end_matches('/');
        let suffix = parts
            .path
            .strip_prefix("/api/v1")
            .ok_or_else(|| AgentApiError::internal("invalid catalog path"))?;
        let sent_token = headers.get(reqwest::header::AUTHORIZATION).cloned();
        let mut request = self
            .client
            .request(
                reqwest::Method::from_bytes(parts.method.as_str().as_bytes())?,
                format!("{base}{suffix}"),
            )
            .headers(headers);
        if parts.transfer == api::HttpTransfer::Sse {
            request = request.header(reqwest::header::ACCEPT, "text/event-stream");
        }
        if let Some(body) = parts.body {
            request = request.json(&body);
        }
        if let RequestBody::Binary(body) = binary {
            request = request.body(body);
        }
        let response = request.send().await.map_err(|error| {
            if error.is_connect() || error.is_timeout() {
                anyhow::Error::new(StartupUnavailable)
            } else {
                anyhow::Error::new(AgentApiError::internal(format!(
                    "deployment unavailable: {error}"
                )))
            }
        })?;
        if !response.status().is_redirection() {
            self.connection
                .accept_session_rotation(response.headers())?;
        }
        if response.status().is_success() {
            return Ok(response);
        }
        let status = response.status();
        let body = response.bytes().await?;
        if let Ok(problem) = serde_json::from_slice::<api::HttpProblem>(&body) {
            let mut detail = self.connection.redact_error(problem.detail);
            if let Some(token) = sent_token
                .as_ref()
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.strip_prefix("Bearer "))
            {
                detail = detail.replace(token, "[credential redacted]");
            }
            let mut error = AgentApiError::new(problem.kind, detail);
            error.model_default_slot = problem.model_default_slot;
            error.submission_id = problem.submission_id;
            error.deleted_universe = problem.deleted_universe;
            error.model_refusal = problem.model_refusal;
            return Err(error.into());
        }
        if matches!(status.as_u16(), 502..=504) {
            return Err(StartupUnavailable.into());
        }
        let kind = match status.as_u16() {
            401 => AgentApiErrorKind::Unauthenticated,
            403 => AgentApiErrorKind::Forbidden,
            _ => AgentApiErrorKind::Internal,
        };
        Err(AgentApiError::new(kind, format!("API request failed: HTTP {status}")).into())
    }
}

/// Why a method cannot address a shared vault, in the words of what the
/// caller asked for.
fn unsupported_in_shared_vault(operation: &str) -> String {
    match operation {
        api::METHOD_CREDENTIALS_LEASE => {
            "a shared vault does not lease credentials; lease from a universe that uses the vault"
                .to_owned()
        }
        _ => format!("{operation} acts on a universe and cannot address a shared vault"),
    }
}

/// On a client addressed at a shared vault, refuse universe methods before
/// sending them. Vault, deployment and connection methods pass.
fn refuse_outside_shared_vault(vault: Option<&str>, operation: &str) -> Result<(), AgentApiError> {
    if vault.is_none() {
        return Ok(());
    }
    let scope = api::method_access(operation).map(|access| access.scope());
    if matches!(
        scope,
        Some(api::MethodScope::Vault | api::MethodScope::Connection | api::MethodScope::Deployment)
    ) {
        Ok(())
    } else {
        Err(AgentApiError::invalid_request(unsupported_in_shared_vault(
            operation,
        )))
    }
}

/// A vault method's parameters with the vault filled in where they leave it
/// out or empty. A config document entry never names its vault: the target
/// it is applied to does.
async fn with_vault<F, Fut>(
    mut params: serde_json::Value,
    vault: F,
) -> Result<serde_json::Value, AgentApiError>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<String, AgentApiError>>,
{
    let Some(fields) = params.as_object_mut() else {
        return Err(AgentApiError::invalid_request(
            "operation parameters must be an object",
        ));
    };
    let named = fields
        .get("vault")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|vault| !vault.is_empty());
    if !named {
        fields.insert(
            "vault".to_owned(),
            serde_json::Value::String(vault().await?),
        );
    }
    Ok(params)
}

enum RequestBody {
    None,
    Binary(reqwest::Body),
}

/// An open blob download whose body starts at `offset` within the blob.
pub(crate) struct BlobDownload {
    pub offset: u64,
    pub response: reqwest::Response,
}

fn content_range_start(headers: &reqwest::header::HeaderMap) -> Option<u64> {
    let value = headers.get(reqwest::header::CONTENT_RANGE)?.to_str().ok()?;
    let range = value.strip_prefix("bytes ")?;
    range.split_once('-')?.0.parse().ok()
}

fn into_api_error(error: anyhow::Error) -> AgentApiError {
    match error.downcast::<AgentApiError>() {
        Ok(error) => error,
        Err(error) => AgentApiError::internal(error.to_string()),
    }
}

pub(crate) fn api_error(error: api::AgentApiError) -> anyhow::Error {
    anyhow::anyhow!("{error}")
}

#[derive(Debug)]
pub(crate) struct StartupUnavailable;
impl std::fmt::Display for StartupUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Deployment connection is temporarily unavailable")
    }
}
impl std::error::Error for StartupUnavailable {}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    async fn fixture(
        status: u16,
        content_type: &str,
        body: Vec<u8>,
    ) -> (HttpAgentApi, tokio::task::JoinHandle<String>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/api/v1", listener.local_addr().unwrap());
        let content_type = content_type.to_owned();
        let task = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(stream);
            let mut headers = String::new();
            loop {
                let mut line = String::new();
                assert!(stream.read_line(&mut line).await.unwrap() > 0);
                headers.push_str(&line);
                if line == "\r\n" {
                    break;
                }
            }
            let response = format!(
                "HTTP/1.1 {status} Response\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            stream
                .get_mut()
                .write_all(response.as_bytes())
                .await
                .unwrap();
            stream.get_mut().write_all(&body).await.unwrap();
            headers
        });
        (
            HttpAgentApi::with_connection(crate::connection::ResolvedConnection {
                name: None,
                endpoint,
                secret: Some("fixture-token".into()),
                universe: Some("team space".into()),
                caller: None,
                ..Default::default()
            }),
            task,
        )
    }

    #[tokio::test(flavor = "current_thread")]
    async fn resources_use_encoded_paths_and_direct_results() {
        let (client, task) = fixture(200, "application/json", br#"{"profiles":[]}"#.to_vec()).await;
        let response: serde_json::Value = client.request("profiles/list", json!({})).await.unwrap();
        assert_eq!(response, json!({"profiles":[]}));
        let headers = task.await.unwrap();
        assert!(headers.starts_with("GET /api/v1/universes/team%20space/profiles HTTP/1.1"));
        assert!(headers.contains("authorization: Bearer fixture-token"));
        assert!(!headers.contains("x-lightspeed-universe"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_vault_addressed_client_sends_credential_methods_to_the_vault() {
        let (client, task) =
            fixture(200, "application/json", br#"{"credentials":[]}"#.to_vec()).await;
        let client = client.in_vault(Some("research shared".into()));
        let response: serde_json::Value = client
            .request(METHOD_CREDENTIALS_LIST, json!({"status":"active"}))
            .await
            .unwrap();
        assert_eq!(response, json!({"credentials":[]}));
        let headers = task.await.unwrap();
        // The selected universe is not part of the address.
        assert!(
            headers.starts_with(
                "GET /api/v1/vaults/research%20shared/credentials?status=active HTTP/1.1"
            ),
            "{headers}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_vault_addressed_client_refuses_universe_methods_before_sending() {
        // Nothing accepts on the listener: a request that reached the
        // network would hang until the test fails, not be refused.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/api/v1", listener.local_addr().unwrap());
        let client = HttpAgentApi::with_connection(crate::connection::ResolvedConnection {
            name: None,
            endpoint,
            secret: Some("fixture-token".into()),
            universe: Some("team space".into()),
            caller: None,
            ..Default::default()
        })
        .in_vault(Some("research-shared".into()));

        let lease = client
            .request::<_, serde_json::Value>(
                api::METHOD_CREDENTIALS_LEASE,
                json!({"credentialId": "tracker"}),
            )
            .await
            .unwrap_err();
        assert_eq!(
            lease.message,
            "a shared vault does not lease credentials; lease from a universe that uses the vault"
        );
        let universe_method = client
            .request::<_, serde_json::Value>(METHOD_MCP_SERVERS_LIST, json!({}))
            .await
            .unwrap_err();
        assert_eq!(
            universe_method.message,
            "mcp/servers/list acts on a universe and cannot address a shared vault"
        );

        // No connection was ever opened.
        let accepted =
            tokio::time::timeout(std::time::Duration::from_millis(50), listener.accept()).await;
        assert!(accepted.is_err(), "a refused operation sent a request");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_universe_selected_by_id_addresses_its_own_vault_by_that_id() {
        let universe = "6f9619ff-8b86-4011-b42d-00cf4fc964ff";
        let (client, task) =
            fixture(200, "application/json", br#"{"credentials":[]}"#.to_vec()).await;
        let client = HttpAgentApi::with_connection(crate::connection::ResolvedConnection {
            universe: Some(universe.into()),
            ..client.connection().clone()
        });
        let _: serde_json::Value = client
            .request(METHOD_CREDENTIALS_LIST, json!({}))
            .await
            .unwrap();
        let headers = task.await.unwrap();
        assert!(
            headers.starts_with(&format!(
                "GET /api/v1/vaults/{universe}/credentials HTTP/1.1"
            )),
            "{headers}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_universe_selected_by_handle_reads_its_own_vault_id_once() {
        let universe = "6f9619ff-8b86-4011-b42d-00cf4fc964ff";
        let (client, task) = fixture(
            200,
            "application/json",
            serde_json::to_vec(&json!({"vaults": [
                {"vaultId": universe, "position": 0, "own": true},
                {"vaultId": "1f9619ff-8b86-4011-b42d-00cf4fc964ff", "position": 1, "own": false, "handle": "team"},
            ]}))
            .unwrap(),
        )
        .await;
        // The fixture's universe is the handle "team space".
        assert_eq!(client.vault().await.unwrap(), universe);
        let headers = task.await.unwrap();
        assert!(
            headers.starts_with("GET /api/v1/universes/team%20space/vaults HTTP/1.1"),
            "{headers}"
        );
        // Read once: a second call sends nothing.
        assert_eq!(client.vault().await.unwrap(), universe);

        // A vault method's own vault is filled in, and one it names is kept.
        let filled = with_vault(json!({"credentialId": "a"}), || client.vault())
            .await
            .unwrap();
        assert_eq!(filled, json!({"credentialId": "a", "vault": universe}));
        let named = with_vault(json!({"vault": "team"}), || client.vault())
            .await
            .unwrap();
        assert_eq!(named, json!({"vault": "team"}));
    }

    #[test]
    fn a_shared_vault_client_passes_vault_and_deployment_methods_only() {
        let shared = Some("shared");
        // A shared vault takes every vault method: none is reserved for a
        // universe's own vault.
        for spec in api::vault_method_manifest() {
            refuse_outside_shared_vault(shared, spec.method).expect(spec.method);
        }
        refuse_outside_shared_vault(shared, api::METHOD_DEPLOYMENT_VAULTS_READ).unwrap();
        for method in [
            api::METHOD_CREDENTIALS_LEASE,
            api::METHOD_VAULTS_LIST,
            METHOD_MCP_SERVERS_LIST,
        ] {
            let error = refuse_outside_shared_vault(shared, method).unwrap_err();
            assert_eq!(error.kind, AgentApiErrorKind::InvalidRequest, "{method}");
        }
        // Without a shared vault nothing is refused here.
        refuse_outside_shared_vault(None, METHOD_MCP_SERVERS_LIST).unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn pending_problem_preserves_submission_and_is_not_startup_unavailability() {
        let body = json!({"type":"about:blank","title":"Gateway Timeout","status":504,"detail":"pending","kind":"operationPending","submissionId":"submission-1"});
        let (client, task) = fixture(
            504,
            "application/problem+json",
            serde_json::to_vec(&body).unwrap(),
        )
        .await;
        let error = client
            .request_connection::<_, serde_json::Value>("profiles/list", json!({}))
            .await
            .unwrap_err();
        let error = error.downcast::<AgentApiError>().unwrap();
        assert_eq!(error.kind, AgentApiErrorKind::OperationPending);
        assert_eq!(error.submission_id.as_deref(), Some("submission-1"));
        task.await.unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn blob_upload_sends_raw_bytes_with_length() {
        let (client, task) = fixture(
            200,
            "application/json",
            br#"{"blobRef":"sha256:test","bytes":5}"#.to_vec(),
        )
        .await;
        let result = client
            .upload_blob("sha256:test", reqwest::Body::from(b"hello".to_vec()), 5)
            .await
            .unwrap();
        assert_eq!(result.bytes, 5);
        let headers = task.await.unwrap();
        assert!(
            headers.starts_with("PUT /api/v1/universes/team%20space/blobs/sha256%3Atest/content")
        );
        assert!(headers.contains("content-type: application/octet-stream"));
        assert!(headers.contains("content-length: 5"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn blob_download_returns_unmodified_binary_bytes() {
        let bytes = vec![0, 255, 128, 1, 10];
        let (client, task) = fixture(200, "application/octet-stream", bytes.clone()).await;
        let download = client
            .open_blob(
                BlobReadParams {
                    blob_ref: "sha256:test".into(),
                },
                0,
            )
            .await
            .unwrap();
        assert_eq!(download.offset, 0);
        assert_eq!(download.response.bytes().await.unwrap().to_vec(), bytes);
        assert!(task.await.unwrap().contains("/blobs/sha256%3Atest/content"));
    }
}
