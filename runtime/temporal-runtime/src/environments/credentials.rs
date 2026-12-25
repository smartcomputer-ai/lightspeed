use super::*;
use crate::credential_vaults::{CredentialReference, resolve_reference_vault};
use crate::gateway::service::credentials_api::{map_credential_error, map_reference_vault_error};

use ::credentials::{
    CredentialId, CredentialProviderId, CredentialProviderStatus, CredentialStatus,
};
use ::environments::{
    EnvironmentCredentialRecord, EnvironmentCredentialSource, EnvironmentCredentialSourceRefusal,
    EnvironmentCredentialStore, ListEnvironmentCredentials, PutEnvironmentCredential,
    require_bindable_credential, require_bindable_provider,
};

impl EnvironmentService {
    pub(crate) async fn bind_environment_credential_record(
        &self,
        params: EnvironmentCredentialBindParams,
    ) -> Result<EnvironmentCredentialBindResponse, AgentApiError> {
        let environment_id = parse_registry_environment_id(params.environment_id)?;
        validate_credential_env_name(&params.env_name)?;
        let source = self.credential_source_from_api(params.source).await?;
        let credential = EnvironmentCredentialStore::bind_credential(
            self.store.as_ref(),
            PutEnvironmentCredential {
                environment_id,
                env_name: params.env_name,
                source,
                created_at_ms: now_ms()?,
            },
        )
        .await
        .map_err(map_environments_error)?;
        Ok(EnvironmentCredentialBindResponse {
            credential: environment_credential_view(credential),
        })
    }

    pub(crate) async fn list_environment_credential_records(
        &self,
        params: EnvironmentCredentialListParams,
    ) -> Result<EnvironmentCredentialListResponse, AgentApiError> {
        let environment_id = parse_registry_environment_id(params.environment_id)?;
        let credentials = EnvironmentCredentialStore::list_credentials(
            self.store.as_ref(),
            ListEnvironmentCredentials { environment_id },
        )
        .await
        .map_err(map_environments_error)?;
        Ok(EnvironmentCredentialListResponse {
            credentials: credentials
                .into_iter()
                .map(environment_credential_view)
                .collect(),
        })
    }

    pub(crate) async fn unbind_environment_credential_record(
        &self,
        params: EnvironmentCredentialUnbindParams,
    ) -> Result<EnvironmentCredentialUnbindResponse, AgentApiError> {
        let environment_id = parse_registry_environment_id(params.environment_id)?;
        validate_credential_env_name(&params.env_name)?;
        let credential = EnvironmentCredentialStore::unbind_credential(
            self.store.as_ref(),
            &environment_id,
            &params.env_name,
        )
        .await
        .map_err(map_environments_error)?;
        Ok(EnvironmentCredentialUnbindResponse {
            credential: environment_credential_view(credential),
        })
    }

    /// Checks a requested source against the stored credential or provider, in
    /// the vault the binding names, or the first vault of the universe's
    /// list that holds it when it names none. The credential resolver repeats
    /// the exposure, provider-kind and bindable rules each time the binding
    /// is resolved, so a binding made before a rule existed is refused there.
    pub(crate) async fn credential_source_from_api(
        &self,
        source: EnvironmentCredentialSourceView,
    ) -> Result<EnvironmentCredentialSource, AgentApiError> {
        let universe_id = self.store.config().universe_id;
        match source {
            EnvironmentCredentialSourceView::Credential {
                credential_id,
                vault,
            } => {
                let credential_id = CredentialId::try_new(credential_id).map_err(|error| {
                    AgentApiError::invalid_request(format!("invalid credential_id: {error}"))
                })?;
                let vault_id = resolve_reference_vault(
                    self.vaults.as_ref(),
                    universe_id,
                    vault.as_deref(),
                    CredentialReference::Credential(&credential_id),
                )
                .await
                .map_err(map_reference_vault_error)?;
                let credential = self
                    .vaults
                    .vault(vault_id)
                    .credentials()
                    .read_credential(&credential_id)
                    .await
                    .map_err(map_credential_error)?;
                credential_source(&credential, vault_id)
            }
            EnvironmentCredentialSourceView::ProviderKey { provider_id, vault } => {
                let provider_id = CredentialProviderId::try_new(provider_id).map_err(|error| {
                    AgentApiError::invalid_request(format!("invalid provider_id: {error}"))
                })?;
                let vault_id = resolve_reference_vault(
                    self.vaults.as_ref(),
                    universe_id,
                    vault.as_deref(),
                    CredentialReference::Provider(&provider_id),
                )
                .await
                .map_err(map_reference_vault_error)?;
                let provider = self
                    .vaults
                    .vault(vault_id)
                    .providers()
                    .read_credential_provider(&provider_id)
                    .await
                    .map_err(map_credential_error)?;
                provider_credential_source(&provider, vault_id)
            }
        }
    }
}

/// The binding source for a stored credential: it must be active and retrievable.
fn credential_source(
    credential: &::credentials::CredentialRecord,
    vault_id: uuid::Uuid,
) -> Result<EnvironmentCredentialSource, AgentApiError> {
    if credential.status != CredentialStatus::Active {
        return Err(AgentApiError::rejected(format!(
            "credential is not active: {}",
            credential.credential_id
        )));
    }
    require_bindable_credential(&credential.credential_id, credential.exposure)
        .map_err(map_credential_source_refusal)?;
    Ok(EnvironmentCredentialSource::Credential {
        credential_id: credential.credential_id.clone(),
        vault_id,
    })
}

/// The binding source for a stored provider: it must be an active model API
/// key provider that holds a key and lets it be bound.
fn provider_credential_source(
    provider: &::credentials::CredentialProviderRecord,
    vault_id: uuid::Uuid,
) -> Result<EnvironmentCredentialSource, AgentApiError> {
    if provider.status != CredentialProviderStatus::Active {
        return Err(AgentApiError::rejected(format!(
            "credential provider is not active: {}",
            provider.provider_id
        )));
    }
    require_bindable_provider(
        &provider.provider_id,
        provider.provider_kind,
        provider.bindable,
    )
    .map_err(map_credential_source_refusal)?;
    // A provider declared before its key is set binds like any other; a
    // command started while it has none fails and says where to set it.
    Ok(EnvironmentCredentialSource::ProviderKey {
        provider_id: provider.provider_id.clone(),
        vault_id,
    })
}

pub(crate) fn environment_credential_view(
    record: EnvironmentCredentialRecord,
) -> EnvironmentCredentialView {
    EnvironmentCredentialView {
        environment_id: record.environment_id.as_str().to_owned(),
        env_name: record.env_name,
        source: credential_source_view(record.source),
        created_at_ms: record.created_at_ms,
        updated_at_ms: record.updated_at_ms,
    }
}

/// A binding's source as reads return it, naming the vault it points into.
fn credential_source_view(source: EnvironmentCredentialSource) -> EnvironmentCredentialSourceView {
    match source {
        EnvironmentCredentialSource::Credential {
            credential_id,
            vault_id,
        } => EnvironmentCredentialSourceView::Credential {
            credential_id: credential_id.as_str().to_owned(),
            vault: Some(vault_id.to_string()),
        },
        EnvironmentCredentialSource::ProviderKey {
            provider_id,
            vault_id,
        } => EnvironmentCredentialSourceView::ProviderKey {
            provider_id: provider_id.as_str().to_owned(),
            vault: Some(vault_id.to_string()),
        },
    }
}

/// A source the binding rules refuse is a rejected request: the caller named
/// an existing credential that may not be bound, and the message says which
/// one to bind instead.
fn map_credential_source_refusal(refusal: EnvironmentCredentialSourceRefusal) -> AgentApiError {
    AgentApiError::rejected(refusal.to_string())
}

pub(crate) fn validate_credential_env_name(value: &str) -> Result<(), AgentApiError> {
    let mut chars = value.chars();
    let Some(first) = chars.next() else {
        return Err(AgentApiError::invalid_request(
            "credential env_name must not be empty",
        ));
    };
    if !(first == '_' || first.is_ascii_alphabetic()) {
        return Err(AgentApiError::invalid_request(format!(
            "invalid credential env_name: {value}"
        )));
    }
    let len = 1 + chars
        .try_fold(0usize, |count, ch| {
            if ch == '_' || ch.is_ascii_alphanumeric() {
                Ok(count + 1)
            } else {
                Err(())
            }
        })
        .map_err(|()| {
            AgentApiError::invalid_request(format!("invalid credential env_name: {value}"))
        })?;
    if len > 128 {
        return Err(AgentApiError::invalid_request(format!(
            "credential env_name is too long: {len} bytes, max 128"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use ::credentials::{
        CreateCredentialProviderRecord, CredentialExposure, CredentialProviderConfig,
        CredentialProviderKind, CredentialRecord, GitHubAppConfig, ModelApiKeyConfig, SecretId,
    };
    use api::AgentApiErrorKind;

    use super::*;

    fn credential(exposure: CredentialExposure, status: CredentialStatus) -> CredentialRecord {
        CredentialRecord {
            credential_id: CredentialId::new("cred_repo"),
            provider_id: "static".to_owned(),
            provider_kind: CredentialProviderKind::StaticToken,
            exposure,
            created_by: api::Attribution::Local,
            display_name: None,
            subject_hint: None,
            scopes: Vec::new(),
            audience: None,
            access_token_secret: Some(SecretId::new("authsec_repo")),
            refresh_token_secret: None,
            oauth_client: None,
            expires_at_ms: None,
            status,
            metadata: serde_json::Value::Object(Default::default()),
            last_leased_at_ms: None,
            lease_count: 0,
            created_at_ms: 1,
            updated_at_ms: 1,
        }
    }

    fn provider(
        provider_id: &str,
        config: CredentialProviderConfig,
        credential_secret: Option<&str>,
    ) -> ::credentials::CredentialProviderRecord {
        CreateCredentialProviderRecord {
            provider_id: CredentialProviderId::new(provider_id),
            display_name: None,
            config,
            credential_secret: credential_secret.map(SecretId::new),
            status: CredentialProviderStatus::Active,
            bindable: None,
            created_at_ms: 1,
        }
        .into_record()
    }

    const VAULT: uuid::Uuid = uuid::Uuid::from_u128(1);

    #[test]
    fn a_retrievable_credential_can_be_bound() {
        assert_eq!(
            credential_source(
                &credential(CredentialExposure::Retrievable, CredentialStatus::Active),
                VAULT
            )
            .expect("retrievable credential binds"),
            EnvironmentCredentialSource::Credential {
                credential_id: CredentialId::new("cred_repo"),
                vault_id: VAULT,
            }
        );
    }

    #[test]
    fn a_retrievable_credential_without_a_value_can_be_bound_before_it_gets_one() {
        let mut unset = credential(CredentialExposure::Retrievable, CredentialStatus::Active);
        unset.access_token_secret = None;
        assert!(credential_source(&unset, VAULT).is_ok());
    }

    #[test]
    fn a_brokered_credential_is_refused_at_bind_time() {
        let error = credential_source(
            &credential(CredentialExposure::Brokered, CredentialStatus::Active),
            VAULT,
        )
        .expect_err("brokered credential must not bind");
        assert_eq!(error.kind, AgentApiErrorKind::Rejected);
        assert_eq!(
            error.message,
            EnvironmentCredentialSourceRefusal::BrokeredCredential {
                credential_id: CredentialId::new("cred_repo"),
            }
            .to_string()
        );
    }

    #[test]
    fn an_inactive_credential_is_refused_at_bind_time() {
        let error = credential_source(
            &credential(CredentialExposure::Retrievable, CredentialStatus::Revoked),
            VAULT,
        )
        .expect_err("revoked credential must not bind");
        assert_eq!(error.kind, AgentApiErrorKind::Rejected);
    }

    #[test]
    fn a_model_api_key_provider_can_be_bound() {
        let record = provider(
            "model:openai",
            CredentialProviderConfig::ModelApiKey(ModelApiKeyConfig::default()),
            Some("authsec_openai"),
        );
        assert_eq!(
            provider_credential_source(&record, VAULT).expect("model API key binds"),
            EnvironmentCredentialSource::ProviderKey {
                provider_id: CredentialProviderId::new("model:openai"),
                vault_id: VAULT,
            }
        );
    }

    #[test]
    fn a_github_app_provider_is_refused_at_bind_time() {
        let record = provider(
            "github",
            CredentialProviderConfig::GitHubApp(GitHubAppConfig {
                app_id: "12345".to_owned(),
                api_base_url: ::credentials::DEFAULT_GITHUB_API_BASE_URL.to_owned(),
            }),
            Some("authsec_github_key"),
        );
        let error = provider_credential_source(&record, VAULT)
            .expect_err("an App private key must not bind");
        assert_eq!(error.kind, AgentApiErrorKind::Rejected);
        assert_eq!(
            error.message,
            EnvironmentCredentialSourceRefusal::GitHubAppProvider {
                provider_id: CredentialProviderId::new("github"),
            }
            .to_string()
        );
    }

    #[test]
    fn a_model_provider_waiting_for_its_key_can_be_bound() {
        let record = provider(
            "model:openai",
            CredentialProviderConfig::ModelApiKey(ModelApiKeyConfig::default()),
            None,
        );
        assert_eq!(
            provider_credential_source(&record, VAULT).expect("binds before its key is set"),
            EnvironmentCredentialSource::ProviderKey {
                provider_id: CredentialProviderId::new("model:openai"),
                vault_id: VAULT,
            }
        );
    }

    #[test]
    fn a_provider_that_is_not_bindable_is_refused_at_bind_time() {
        let mut record = provider(
            "model:openai",
            CredentialProviderConfig::ModelApiKey(ModelApiKeyConfig::default()),
            Some("authsec_openai"),
        );
        record.bindable = false;
        let error = provider_credential_source(&record, VAULT)
            .expect_err("a provider kept from machines must not bind");
        assert_eq!(error.kind, AgentApiErrorKind::Rejected);
        assert_eq!(
            error.message,
            EnvironmentCredentialSourceRefusal::ProviderNotBindable {
                provider_id: CredentialProviderId::new("model:openai"),
            }
            .to_string()
        );
    }

    #[test]
    fn a_binding_view_names_its_vault() {
        let view = credential_source_view(EnvironmentCredentialSource::Credential {
            credential_id: CredentialId::new("cred_repo"),
            vault_id: VAULT,
        });
        assert_eq!(
            view,
            EnvironmentCredentialSourceView::Credential {
                credential_id: "cred_repo".to_owned(),
                vault: Some(VAULT.to_string()),
            }
        );
    }
}
