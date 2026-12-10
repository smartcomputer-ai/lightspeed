//! The methods that manage a vault's contents, on the gateway API bound to
//! that vault: a universe's own vault, or a shared vault.
//!
//! A request reaches a universe's own vault by the universe's id and is then
//! a request to that universe: it is authorized as the universe action
//! [`api::VaultAction::on_own_vault`] names. A shared vault belongs to the
//! deployment, so a request for one must address the deployment.

use super::*;

impl GatewayAgentApi {
    /// Admit a vault method on this API's vault.
    pub(crate) async fn authorize_vault_method(
        &self,
        method: &str,
        resource: Option<ResourceRef>,
    ) -> Result<(), AgentApiError> {
        let scope = crate::gateway::request_context::request_context()?.scope;
        match vault_admission(method, self.addresses_shared_vault(), scope)? {
            Some(requirement) => {
                self.authorize_requirement(method, requirement, resource)
                    .await
            }
            None => Ok(()),
        }
    }

    /// The universe's vaults in lookup order, each with the non-secret
    /// metadata of what it holds.
    pub(super) async fn universe_vault_list(
        &self,
    ) -> Result<api::UniverseVaultListResponse, AgentApiError> {
        let entries = store_pg::read_universe_vaults(self.vaults.pool(), self.universe_id())
            .await
            .map_err(|error| AgentApiError::internal(error.to_string()))?;
        if entries.is_empty() {
            return Err(AgentApiError::not_found("unknown universe"));
        }
        universe_vault_views(&self.vaults, entries).await
    }
}

/// How a vault method is admitted. On a universe's own vault it is a
/// request to that universe under the universe action its vault action names,
/// returned for the universe's own authorization. On a shared vault the
/// request must address the deployment.
pub(super) fn vault_admission(
    method: &str,
    shared_vault: bool,
    scope: api::AccessScope,
) -> Result<Option<api::MethodAccess>, AgentApiError> {
    let Some(api::MethodAccess::Vault(action)) = api::method_access(method) else {
        return Err(AgentApiError::forbidden());
    };
    if !shared_vault {
        return Ok(Some(api::MethodAccess::Universe(action.on_own_vault())));
    }
    if scope != api::AccessScope::Deployment {
        return Err(AgentApiError::forbidden());
    }
    Ok(None)
}

/// The views of a universe's vault list, with each vault's contents.
pub(crate) async fn universe_vault_views(
    vaults: &CredentialVaults,
    entries: Vec<store_pg::UniverseVaultEntry>,
) -> Result<api::UniverseVaultListResponse, AgentApiError> {
    let mut views = Vec::with_capacity(entries.len());
    for entry in entries {
        let vault = vaults.vault(entry.vault_id);
        let credentials = vault
            .credentials()
            .list_credentials(credentials::ListCredentials::default())
            .await
            .map_err(map_credential_error)?
            .into_iter()
            .map(|record| credential_view(record, entry.vault_id))
            .collect();
        let providers = vault
            .providers()
            .list_credential_providers()
            .await
            .map_err(map_credential_error)?
            .into_iter()
            .map(|record| credential_provider_view(record, entry.vault_id))
            .collect();
        views.push(api::UniverseVaultView {
            vault_id: entry.vault_id.to_string(),
            position: entry.position,
            own: entry.own,
            handle: entry.handle,
            display_name: entry.display_name,
            credentials,
            providers,
        });
    }
    Ok(api::UniverseVaultListResponse { vaults: views })
}

#[async_trait]
impl api::VaultApiService for GatewayAgentApi {
    async fn create_credential(
        &self,
        params: CredentialCreateParams,
    ) -> Result<CredentialCreateResponse, AgentApiError> {
        self.authorize_vault_method(METHOD_CREDENTIALS_CREATE, None)
            .await?;
        let draft = credential_create_draft(params, now_ms()?)?;
        if self.addresses_shared_vault() {
            credentials::validate_shared_vault_credential(
                draft.credential.exposure,
                draft.credential.audience.as_deref(),
            )
            .map_err(map_credential_error)?;
        }
        let record = credentials_api::create_token_credential(
            self.store.as_ref(),
            self.store.as_ref(),
            Some(self.store.as_ref()),
            draft,
        )
        .await?;
        Ok(CredentialCreateResponse {
            credential: credential_view(record, self.credential_vault_id()),
        })
    }

    async fn list_credentials(
        &self,
        params: CredentialListParams,
    ) -> Result<CredentialListResponse, AgentApiError> {
        self.authorize_vault_method(METHOD_CREDENTIALS_LIST, None)
            .await?;
        self.list_credential_records(params).await
    }

    async fn read_credential(
        &self,
        params: CredentialReadParams,
    ) -> Result<CredentialReadResponse, AgentApiError> {
        self.authorize_vault_method(METHOD_CREDENTIALS_READ, None)
            .await?;
        self.read_credential_record(params).await
    }

    async fn put_credential(
        &self,
        params: CredentialPutParams,
    ) -> Result<CredentialPutResponse, AgentApiError> {
        self.authorize_vault_method(METHOD_CREDENTIALS_PUT, None)
            .await?;
        self.put_credential_record(params).await
    }

    async fn revoke_credential(
        &self,
        params: CredentialRevokeParams,
    ) -> Result<CredentialRevokeResponse, AgentApiError> {
        self.authorize_vault_method(METHOD_CREDENTIALS_REVOKE, None)
            .await?;
        self.revoke_credential_record(params).await
    }

    async fn create_credential_provider(
        &self,
        params: CredentialProviderCreateParams,
    ) -> Result<CredentialProviderCreateResponse, AgentApiError> {
        self.authorize_vault_method(METHOD_PROVIDERS_CREATE, None)
            .await?;
        let draft = credential_provider_create_draft(params, now_ms()?)?;
        credentials_api::refuse_model_oauth_in_shared_vault(
            self.addresses_shared_vault(),
            &draft.provider.config,
        )?;
        // A model_oauth binding must point at a real, active credential of the
        // same vault; validate before committing the provider row.
        self.validate_model_oauth_credential(&draft.provider.config)
            .await?;
        self.validate_model_endpoint_header_credentials(&draft.provider.config)
            .await?;
        // The secret must exist before the provider row: credentials_providers
        // carries a foreign key into credentials_secrets.
        if let Some(secret) = &draft.secret {
            self.store
                .put_secret(secret.clone())
                .await
                .map_err(map_credential_error)?;
        }
        match self.store.create_credential_provider(draft.provider).await {
            Ok(record) => {
                self.model_discovery.invalidate_credential_provider(
                    self.credential_vault_id(),
                    record.provider_id.as_str(),
                );
                Ok(CredentialProviderCreateResponse {
                    provider: credential_provider_view(record, self.credential_vault_id()),
                })
            }
            Err(error) => {
                if let Some(secret) = &draft.secret {
                    let _ = self.store.delete_secret(&secret.secret_id).await;
                }
                Err(map_credential_error(error))
            }
        }
    }

    async fn put_credential_provider(
        &self,
        params: CredentialProviderPutParams,
    ) -> Result<CredentialProviderPutResponse, AgentApiError> {
        self.authorize_vault_method(METHOD_PROVIDERS_PUT, None)
            .await?;
        self.put_credential_provider_record(params).await
    }

    async fn list_credential_providers(
        &self,
        params: CredentialProviderListParams,
    ) -> Result<CredentialProviderListResponse, AgentApiError> {
        self.authorize_vault_method(METHOD_PROVIDERS_LIST, None)
            .await?;
        self.list_credential_provider_records(params).await
    }

    async fn read_credential_provider(
        &self,
        params: CredentialProviderReadParams,
    ) -> Result<CredentialProviderReadResponse, AgentApiError> {
        self.authorize_vault_method(METHOD_PROVIDERS_READ, None)
            .await?;
        self.read_credential_provider_record(params).await
    }

    async fn delete_credential_provider(
        &self,
        params: CredentialProviderDeleteParams,
    ) -> Result<CredentialProviderDeleteResponse, AgentApiError> {
        self.authorize_vault_method(METHOD_PROVIDERS_DELETE, None)
            .await?;
        self.delete_credential_provider_record(params).await
    }

    async fn list_provider_installations(
        &self,
        params: ProviderInstallationListParams,
    ) -> Result<ProviderInstallationListResponse, AgentApiError> {
        self.authorize_vault_method(METHOD_PROVIDERS_INSTALLATIONS_LIST, None)
            .await?;
        self.list_github_installation_records(params).await
    }

    async fn connect_provider_installation(
        &self,
        params: ProviderInstallationConnectParams,
    ) -> Result<ProviderInstallationConnectResponse, AgentApiError> {
        self.authorize_vault_method(METHOD_PROVIDERS_INSTALLATIONS_CONNECT, None)
            .await?;
        self.connect_provider_installation_record(params).await
    }
}

#[cfg(test)]
mod tests {
    use api::{AccessScope, AgentApiErrorKind, MethodAccess, UniverseAction};

    use super::vault_admission;

    #[test]
    fn an_own_vault_is_admitted_as_its_universe_and_a_shared_one_as_the_deployment() {
        let universe = AccessScope::Universe {
            universe_id: uuid::Uuid::from_u128(1),
        };
        // A universe's own vault: the universe action decides, and the
        // universe's own admission checks the request is for it.
        assert_eq!(
            vault_admission(api::METHOD_CREDENTIALS_LIST, false, universe).unwrap(),
            Some(MethodAccess::Universe(UniverseAction::Read))
        );
        assert_eq!(
            vault_admission(api::METHOD_CREDENTIALS_CREATE, false, universe).unwrap(),
            Some(MethodAccess::Universe(UniverseAction::ConfigureResource))
        );

        // A shared vault: only a request that addresses the deployment, for
        // every vault method.
        for method in [api::METHOD_PROVIDERS_PUT, api::METHOD_CREDENTIALS_CREATE] {
            assert_eq!(
                vault_admission(method, true, AccessScope::Deployment).unwrap(),
                None,
                "{method}"
            );
        }
        assert_eq!(
            vault_admission(api::METHOD_PROVIDERS_PUT, true, universe)
                .unwrap_err()
                .kind,
            AgentApiErrorKind::Forbidden
        );

        // Only vault methods are admitted here.
        assert_eq!(
            vault_admission(api::METHOD_VAULTS_LIST, false, universe)
                .unwrap_err()
                .kind,
            AgentApiErrorKind::Forbidden
        );
    }
}
