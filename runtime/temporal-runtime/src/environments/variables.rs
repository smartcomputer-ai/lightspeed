//! The variables of an environment: what its commands receive, and which of
//! them they start without at the moment.
//!
//! A secret is a reference into a vault. Setting one checks that its
//! credential or provider may leave the runtime; the same rules are applied
//! again whenever a command is started, because either may have changed since.

use super::variable_sources::{credential_problem, provider_problem};
use super::*;
use crate::credential_vaults::{CredentialReference, VaultDirectory, resolve_reference_vault};
use crate::gateway::service::credentials_api::{map_credential_error, map_reference_vault_error};

use ::credentials::{
    CredentialId, CredentialProviderId, CredentialProviderRecord, CredentialProviderStatus,
    CredentialRecord, CredentialRegistryError, CredentialStatus,
};
use ::environments::{
    EnvironmentStore, EnvironmentVariableDelivery, EnvironmentVariableDraft,
    EnvironmentVariableRecord, EnvironmentVariableSource, EnvironmentVariableSourceRefusal,
    EnvironmentVariableStore, PutEnvironmentVariables, require_bindable_credential,
    require_bindable_provider, validate_settable_variable_name,
};
use futures_util::{StreamExt, TryStreamExt, stream};
use std::collections::BTreeSet;
use uuid::Uuid;

/// Credentials and providers that one request reads at the same time.
const CONCURRENT_READS: usize = 8;

impl EnvironmentService {
    pub(crate) fn variables(&self) -> EnvironmentVariables<'_> {
        EnvironmentVariables {
            universe_id: self.store.config().universe_id,
            environments: self.store.as_ref(),
            variables: self.store.as_ref(),
            vaults: self.vaults.as_ref(),
        }
    }
}

/// The variables of one universe's environments, over its stores.
#[derive(Clone, Copy)]
pub(crate) struct EnvironmentVariables<'a> {
    universe_id: Uuid,
    environments: &'a dyn EnvironmentStore,
    variables: &'a dyn EnvironmentVariableStore,
    vaults: &'a dyn VaultDirectory,
}

impl EnvironmentVariables<'_> {
    /// `environments/variables/put`: set the named variables, all or none.
    pub(crate) async fn put(
        &self,
        params: EnvironmentVariablePutParams,
    ) -> Result<EnvironmentVariablePutResponse, AgentApiError> {
        let environment_id = parse_registry_environment_id(params.environment_id)?;
        let variables = self.drafts(params.variables).await?;
        let written = self
            .variables
            .put_variables(PutEnvironmentVariables {
                environment_id,
                variables,
                create_only: params.create_only,
                at_ms: now_ms()?,
            })
            .await
            .map_err(map_environments_error)?;
        Ok(EnvironmentVariablePutResponse {
            variables: self.views(written).await?,
        })
    }

    /// `environments/variables/list`.
    pub(crate) async fn list(
        &self,
        params: EnvironmentVariableListParams,
    ) -> Result<EnvironmentVariableListResponse, AgentApiError> {
        let environment_id = parse_registry_environment_id(params.environment_id)?;
        // Its variables alone do not tell an unknown environment from one
        // without any.
        self.environments
            .read_environment(&environment_id)
            .await
            .map_err(map_environments_error)?;
        let records = self
            .variables
            .list_variables(&environment_id)
            .await
            .map_err(map_environments_error)?;
        Ok(EnvironmentVariableListResponse {
            variables: self.views(records).await?,
        })
    }

    /// `environments/variables/delete`.
    pub(crate) async fn delete(
        &self,
        params: EnvironmentVariableDeleteParams,
    ) -> Result<EnvironmentVariableDeleteResponse, AgentApiError> {
        let environment_id = parse_registry_environment_id(params.environment_id)?;
        let deleted = self
            .variables
            .delete_variable(&environment_id, &params.name)
            .await
            .map_err(map_environments_error)?;
        Ok(EnvironmentVariableDeleteResponse {
            variable: variable_view(deleted, None),
        })
    }

    /// What a caller sets, with every secret found in a vault of the
    /// universe and allowed on a machine. The error names the variable.
    pub(crate) async fn drafts(
        &self,
        inputs: BTreeMap<String, EnvironmentVariableInput>,
    ) -> Result<BTreeMap<String, EnvironmentVariableDraft>, AgentApiError> {
        for name in inputs.keys() {
            validate_settable_variable_name(name).map_err(map_environments_error)?;
        }
        stream::iter(inputs)
            .map(|(name, input)| async move {
                let source = self
                    .source(input.source)
                    .await
                    .map_err(|error| AgentApiError {
                        message: format!("variable {name}: {}", error.message),
                        ..error
                    })?;
                let draft = EnvironmentVariableDraft {
                    source,
                    delivery: match input.delivery {
                        EnvironmentVariableDeliveryView::Value => {
                            EnvironmentVariableDelivery::Value
                        }
                        EnvironmentVariableDeliveryView::File => EnvironmentVariableDelivery::File,
                    },
                    description: clean_description(input.description),
                    metadata: input.metadata,
                };
                Ok((name, draft))
            })
            .buffered(CONCURRENT_READS)
            .try_collect()
            .await
    }

    /// The source a request names. A secret is looked up in the vault it
    /// names, or in the first vault of the universe's list that holds it.
    async fn source(
        &self,
        source: EnvironmentVariableSourceView,
    ) -> Result<EnvironmentVariableSource, AgentApiError> {
        match source {
            EnvironmentVariableSourceView::Value { value } => {
                Ok(EnvironmentVariableSource::Value { value })
            }
            EnvironmentVariableSourceView::Credential {
                credential_id,
                vault,
            } => {
                let credential_id = CredentialId::try_new(credential_id).map_err(|error| {
                    AgentApiError::invalid_request(format!("invalid credential id: {error}"))
                })?;
                let vault_id = self
                    .vault(vault, CredentialReference::Credential(&credential_id))
                    .await?;
                let credential = self
                    .vaults
                    .vault(vault_id)
                    .credentials()
                    .read_credential(&credential_id)
                    .await
                    .map_err(map_credential_error)?;
                credential_source(&credential, vault_id)
            }
            EnvironmentVariableSourceView::ProviderKey { provider_id, vault } => {
                let provider_id = CredentialProviderId::try_new(provider_id).map_err(|error| {
                    AgentApiError::invalid_request(format!("invalid provider id: {error}"))
                })?;
                let vault_id = self
                    .vault(vault, CredentialReference::Provider(&provider_id))
                    .await?;
                let provider = self
                    .vaults
                    .vault(vault_id)
                    .providers()
                    .read_credential_provider(&provider_id)
                    .await
                    .map_err(map_credential_error)?;
                provider_key_source(&provider, vault_id)
            }
        }
    }

    async fn vault(
        &self,
        vault: Option<String>,
        reference: CredentialReference<'_>,
    ) -> Result<Uuid, AgentApiError> {
        resolve_reference_vault(self.vaults, self.universe_id, vault.as_deref(), reference)
            .await
            .map_err(map_reference_vault_error)
    }

    /// The records as reads return them, each with what keeps commands from
    /// getting it.
    async fn views(
        &self,
        records: Vec<EnvironmentVariableRecord>,
    ) -> Result<Vec<EnvironmentVariableView>, AgentApiError> {
        let problems = self.problems(&records, now_ms()?).await;
        Ok(records
            .into_iter()
            .map(|record| {
                let problem = problems.get(&record.source).cloned();
                variable_view(record, problem)
            })
            .collect())
    }

    /// The sources that cannot supply a value at the moment. Several
    /// variables may share a source, which is read once.
    async fn problems(
        &self,
        records: &[EnvironmentVariableRecord],
        now_ms: i64,
    ) -> BTreeMap<EnvironmentVariableSource, String> {
        let secrets: BTreeSet<_> = records
            .iter()
            .map(|record| &record.source)
            .filter(|source| source.is_secret())
            .cloned()
            .collect();
        stream::iter(secrets)
            .map(|source| async move {
                let problem = self.problem(&source, now_ms).await?;
                Some((source, problem))
            })
            .buffer_unordered(CONCURRENT_READS)
            .filter_map(|problem| async move { problem })
            .collect()
            .await
    }

    async fn problem(&self, source: &EnvironmentVariableSource, now_ms: i64) -> Option<String> {
        match source {
            EnvironmentVariableSource::Value { .. } => None,
            EnvironmentVariableSource::Credential {
                credential_id,
                vault_id,
            } => {
                let vault = self.vaults.vault(*vault_id);
                match vault.credentials().read_credential(credential_id).await {
                    Ok(credential) => credential_problem(&credential, now_ms),
                    Err(error) => Some(unreadable(&format!("credential {credential_id}"), &error)),
                }
            }
            EnvironmentVariableSource::ProviderKey {
                provider_id,
                vault_id,
            } => {
                let vault = self.vaults.vault(*vault_id);
                match vault
                    .providers()
                    .read_credential_provider(provider_id)
                    .await
                {
                    Ok(provider) => provider_problem(&provider),
                    Err(error) => {
                        Some(unreadable(&format!("model provider {provider_id}"), &error))
                    }
                }
            }
        }
    }
}

/// A source that cannot be read is the problem of its variables alone, so
/// the others are still listed.
fn unreadable(what: &str, error: &CredentialRegistryError) -> String {
    match error {
        CredentialRegistryError::CredentialNotFound { .. }
        | CredentialRegistryError::ProviderNotFound { .. } => format!("{what} no longer exists"),
        error => {
            tracing::warn!(target: "temporal_runtime", %error, source = what, "the source of an environment variable could not be read");
            format!("{what} could not be read just now")
        }
    }
}

/// The source of a variable with a stored credential: active, and allowed
/// to leave the runtime. It may still wait for its value.
fn credential_source(
    credential: &CredentialRecord,
    vault_id: Uuid,
) -> Result<EnvironmentVariableSource, AgentApiError> {
    if credential.status != CredentialStatus::Active {
        return Err(AgentApiError::rejected(format!(
            "credential is not active: {}",
            credential.credential_id
        )));
    }
    require_bindable_credential(&credential.credential_id, credential.exposure)
        .map_err(refused_source)?;
    Ok(EnvironmentVariableSource::Credential {
        credential_id: credential.credential_id.clone(),
        vault_id,
    })
}

/// The source of a variable with the key of a stored provider: an active
/// model API key provider that allows it. It may still wait for its key.
fn provider_key_source(
    provider: &CredentialProviderRecord,
    vault_id: Uuid,
) -> Result<EnvironmentVariableSource, AgentApiError> {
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
    .map_err(refused_source)?;
    Ok(EnvironmentVariableSource::ProviderKey {
        provider_id: provider.provider_id.clone(),
        vault_id,
    })
}

/// The caller named a source that exists and may not be used; the message
/// says which one to use instead.
fn refused_source(refusal: EnvironmentVariableSourceRefusal) -> AgentApiError {
    AgentApiError::rejected(refusal.to_string())
}

fn variable_view(
    record: EnvironmentVariableRecord,
    problem: Option<String>,
) -> EnvironmentVariableView {
    EnvironmentVariableView {
        environment_id: record.environment_id.to_string(),
        name: record.name,
        source: source_view(record.source),
        delivery: match record.delivery {
            EnvironmentVariableDelivery::Value => EnvironmentVariableDeliveryView::Value,
            EnvironmentVariableDelivery::File => EnvironmentVariableDeliveryView::File,
        },
        description: record.description,
        metadata: record.metadata,
        problem,
        created_at_ms: record.created_at_ms,
        updated_at_ms: record.updated_at_ms,
    }
}

/// A source as reads return it; a secret names the vault it is in.
fn source_view(source: EnvironmentVariableSource) -> EnvironmentVariableSourceView {
    match source {
        EnvironmentVariableSource::Value { value } => {
            EnvironmentVariableSourceView::Value { value }
        }
        EnvironmentVariableSource::Credential {
            credential_id,
            vault_id,
        } => EnvironmentVariableSourceView::Credential {
            credential_id: credential_id.to_string(),
            vault: Some(vault_id.to_string()),
        },
        EnvironmentVariableSource::ProviderKey {
            provider_id,
            vault_id,
        } => EnvironmentVariableSourceView::ProviderKey {
            provider_id: provider_id.to_string(),
            vault: Some(vault_id.to_string()),
        },
    }
}

#[cfg(test)]
mod tests {
    use ::credentials::{
        CreateCredentialProviderRecord, CreateCredentialRecord, CredentialExposure,
        CredentialProviderConfig, CredentialProviderKind, GitHubAppConfig, ModelApiKeyConfig,
        SecretId,
    };
    use ::environments::{
        CreateExternalEnvironment, EnvironmentEndpoint, EnvironmentId,
        EnvironmentProvisionRequestId, InMemoryEnvironmentRegistryStore,
    };

    use super::*;
    use crate::credential_vaults::testing::{MemoryVault, MemoryVaults};

    const UNIVERSE: Uuid = Uuid::from_u128(1);
    const SHARED: Uuid = Uuid::from_u128(10);
    const ENVIRONMENT: &str = "machine";

    struct Fixture {
        store: InMemoryEnvironmentRegistryStore,
        vaults: MemoryVaults,
    }

    impl Fixture {
        /// One open environment, and an own and a shared vault.
        async fn new() -> Self {
            let store = InMemoryEnvironmentRegistryStore::new();
            store
                .create_external_environment(CreateExternalEnvironment {
                    request_id: EnvironmentProvisionRequestId::new("request"),
                    environment_id: EnvironmentId::new(ENVIRONMENT),
                    endpoint: EnvironmentEndpoint::parse("ws://127.0.0.1:1").unwrap(),
                    display_name: None,
                    metadata: BTreeMap::new(),
                    created_at_ms: 1,
                })
                .await
                .unwrap();
            let vaults = MemoryVaults::new();
            vaults.shared(SHARED, "team");
            vaults.attach(UNIVERSE, &[SHARED]);
            Self { store, vaults }
        }

        fn variables(&self) -> EnvironmentVariables<'_> {
            EnvironmentVariables {
                universe_id: UNIVERSE,
                environments: &self.store,
                variables: &self.store,
                vaults: &self.vaults,
            }
        }

        fn own(&self) -> MemoryVault {
            self.vaults.memory(UNIVERSE)
        }

        async fn put(
            &self,
            variables: Vec<(&str, EnvironmentVariableInput)>,
        ) -> Result<Vec<EnvironmentVariableView>, AgentApiError> {
            self.variables()
                .put(put_params(variables))
                .await
                .map(|response| response.variables)
        }

        async fn list(&self) -> Vec<EnvironmentVariableView> {
            self.variables()
                .list(EnvironmentVariableListParams {
                    environment_id: ENVIRONMENT.to_owned(),
                })
                .await
                .expect("list")
                .variables
        }
    }

    fn put_params(
        variables: Vec<(&str, EnvironmentVariableInput)>,
    ) -> EnvironmentVariablePutParams {
        EnvironmentVariablePutParams {
            environment_id: ENVIRONMENT.to_owned(),
            variables: variables
                .into_iter()
                .map(|(name, input)| (name.to_owned(), input))
                .collect(),
            create_only: false,
        }
    }

    fn input(source: EnvironmentVariableSourceView) -> EnvironmentVariableInput {
        EnvironmentVariableInput {
            source,
            delivery: EnvironmentVariableDeliveryView::Value,
            description: None,
            metadata: BTreeMap::new(),
        }
    }

    fn plain(value: &str) -> EnvironmentVariableInput {
        input(EnvironmentVariableSourceView::Value {
            value: value.to_owned(),
        })
    }

    fn credential_input(credential_id: &str, vault: Option<&str>) -> EnvironmentVariableInput {
        input(EnvironmentVariableSourceView::Credential {
            credential_id: credential_id.to_owned(),
            vault: vault.map(str::to_owned),
        })
    }

    fn provider_input(provider_id: &str) -> EnvironmentVariableInput {
        input(EnvironmentVariableSourceView::ProviderKey {
            provider_id: provider_id.to_owned(),
            vault: None,
        })
    }

    /// An active, retrievable static token credential with a value.
    fn credential(credential_id: &str) -> CreateCredentialRecord {
        CreateCredentialRecord {
            credential_id: CredentialId::new(credential_id),
            provider_id: "static".to_owned(),
            provider_kind: CredentialProviderKind::StaticToken,
            exposure: CredentialExposure::Retrievable,
            created_by: api::Attribution::Local,
            display_name: None,
            subject_hint: None,
            scopes: Vec::new(),
            audience: None,
            access_token_secret: Some(SecretId::new(format!("authsec_{credential_id}"))),
            refresh_token_secret: None,
            oauth_client: None,
            expires_at_ms: None,
            status: CredentialStatus::Active,
            metadata: serde_json::Value::Object(Default::default()),
            created_at_ms: 1,
        }
    }

    async fn store_credential(vault: &MemoryVault, record: CreateCredentialRecord) {
        ::credentials::CredentialStore::create_credential(vault.credentials.as_ref(), record)
            .await
            .expect("store credential");
    }

    fn provider(provider_id: &str, config: CredentialProviderConfig) -> CredentialProviderRecord {
        CreateCredentialProviderRecord {
            provider_id: CredentialProviderId::new(provider_id),
            display_name: None,
            config,
            credential_secret: Some(SecretId::new("authsec_provider")),
            status: CredentialProviderStatus::Active,
            bindable: None,
            created_at_ms: 1,
        }
        .into_record()
    }

    fn model_provider() -> CredentialProviderRecord {
        provider(
            "model:openai",
            CredentialProviderConfig::ModelApiKey(ModelApiKeyConfig::default()),
        )
    }

    #[tokio::test(flavor = "current_thread")]
    async fn plain_values_and_secrets_are_set_together_and_read_back_in_name_order() {
        let fixture = Fixture::new().await;
        store_credential(&fixture.own(), credential("cred_jira")).await;
        let mut token = credential_input("cred_jira", None);
        token.delivery = EnvironmentVariableDeliveryView::File;
        token.description = Some("  read-only login for the ledger \n".to_owned());
        let mut region = plain("eu-west-1");
        region.description = Some(" \n".to_owned());
        region.metadata = [("portal".to_owned(), "aws".to_owned())].into();

        let written = fixture
            .put(vec![("JIRA_TOKEN", token), ("AWS_REGION", region)])
            .await
            .expect("put");
        assert_eq!(
            written
                .iter()
                .map(|variable| variable.name.as_str())
                .collect::<Vec<_>>(),
            ["AWS_REGION", "JIRA_TOKEN"]
        );
        assert_eq!(written[0].description, None, "an empty description is none");
        assert_eq!(written[0].metadata["portal"], "aws");
        assert_eq!(
            written[1].description.as_deref(),
            Some("read-only login for the ledger")
        );
        assert_eq!(written[1].delivery, EnvironmentVariableDeliveryView::File);
        assert_eq!(
            written[1].source,
            EnvironmentVariableSourceView::Credential {
                credential_id: "cred_jira".to_owned(),
                vault: Some(UNIVERSE.to_string()),
            }
        );
        assert!(written.iter().all(|variable| variable.problem.is_none()));
        assert_eq!(fixture.list().await, written);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_secret_is_found_in_a_shared_vault_or_in_the_one_that_is_named() {
        let fixture = Fixture::new().await;
        store_credential(&fixture.vaults.memory(SHARED), credential("cred_team")).await;
        let written = fixture
            .put(vec![
                ("BY_LOOKUP", credential_input("cred_team", None)),
                ("BY_HANDLE", credential_input("cred_team", Some("team"))),
            ])
            .await
            .expect("put");
        for variable in &written {
            assert_eq!(
                variable.source,
                EnvironmentVariableSourceView::Credential {
                    credential_id: "cred_team".to_owned(),
                    vault: Some(SHARED.to_string()),
                },
                "{}",
                variable.name
            );
        }
        let unknown = fixture
            .put(vec![(
                "OTHER",
                credential_input("cred_team", Some("elsewhere")),
            )])
            .await
            .expect_err("a vault the universe does not have");
        assert_eq!(unknown.kind, AgentApiErrorKind::InvalidRequest);
        assert!(unknown.message.starts_with("variable OTHER: "));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn every_variable_says_what_keeps_it_from_commands() {
        let fixture = Fixture::new().await;
        let own = fixture.own();
        store_credential(&own, credential("cred_good")).await;
        store_credential(
            &own,
            CreateCredentialRecord {
                access_token_secret: None,
                ..credential("cred_empty")
            },
        )
        .await;
        store_credential(
            &own,
            CreateCredentialRecord {
                expires_at_ms: Some(2),
                ..credential("cred_old")
            },
        )
        .await;
        store_credential(&own, credential("cred_revoked")).await;
        store_credential(&own, credential("cred_deleted")).await;
        crate::credential_vaults::testing::declare_model_key(
            &own,
            "openai",
            None,
            CredentialProviderStatus::Active,
        )
        .await;
        // A credential or provider may still wait for its value.
        fixture
            .put(vec![
                ("GOOD", credential_input("cred_good", None)),
                ("GOOD_TOO", credential_input("cred_good", None)),
                ("EMPTY", credential_input("cred_empty", None)),
                ("OLD", credential_input("cred_old", None)),
                ("REVOKED", credential_input("cred_revoked", None)),
                ("DELETED", credential_input("cred_deleted", None)),
                ("OPENAI_API_KEY", provider_input("model:openai")),
                ("PLAIN", plain("x")),
            ])
            .await
            .expect("put");
        ::credentials::CredentialStore::update_credential_status(
            own.credentials.as_ref(),
            &CredentialId::new("cred_revoked"),
            CredentialStatus::Revoked,
            3,
        )
        .await
        .expect("revoke");
        ::credentials::CredentialStore::delete_credential(
            own.credentials.as_ref(),
            &CredentialId::new("cred_deleted"),
        )
        .await
        .expect("delete");

        let problems: BTreeMap<_, _> = fixture
            .list()
            .await
            .into_iter()
            .map(|variable| (variable.name, variable.problem))
            .collect();
        for name in ["GOOD", "GOOD_TOO", "PLAIN"] {
            assert_eq!(problems[name], None, "{name}");
        }
        for (name, reason) in [
            ("EMPTY", "no value yet"),
            ("OLD", "expired"),
            ("REVOKED", "revoked"),
            ("DELETED", "no longer exists"),
            ("OPENAI_API_KEY", "openai"),
        ] {
            let problem = problems[name].as_deref().unwrap_or_default();
            assert!(problem.contains(reason), "{name}: {problem:?}");
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn create_only_names_the_variable_that_exists() {
        let fixture = Fixture::new().await;
        fixture
            .put(vec![("AWS_REGION", plain("eu-west-1"))])
            .await
            .expect("put");
        let conflict = fixture
            .variables()
            .put(EnvironmentVariablePutParams {
                create_only: true,
                ..put_params(vec![("AWS_REGION", plain("x")), ("OTHER", plain("y"))])
            })
            .await
            .expect_err("the name exists");
        assert_eq!(conflict.kind, AgentApiErrorKind::Conflict);
        assert!(
            conflict.message.contains("AWS_REGION"),
            "{}",
            conflict.message
        );
        let listed = fixture.list().await;
        assert_eq!(listed.len(), 1, "nothing of a refused request is written");
        assert_eq!(
            listed[0].source,
            EnvironmentVariableSourceView::Value {
                value: "eu-west-1".to_owned()
            }
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn unknown_environments_and_reserved_names_are_refused() {
        let fixture = Fixture::new().await;
        let missing = fixture
            .variables()
            .list(EnvironmentVariableListParams {
                environment_id: "elsewhere".to_owned(),
            })
            .await
            .expect_err("no such environment");
        assert_eq!(missing.kind, AgentApiErrorKind::NotFound);
        for name in ["PATH", "lightspeed_token", "A-B", ""] {
            let refused = fixture
                .put(vec![(name, plain("x"))])
                .await
                .expect_err("a name nobody may set");
            assert_eq!(refused.kind, AgentApiErrorKind::InvalidRequest, "{name}");
        }
        let missing = fixture
            .put(vec![("TOKEN", credential_input("cred_missing", None))])
            .await
            .expect_err("no such credential");
        assert_eq!(missing.kind, AgentApiErrorKind::NotFound);
        assert!(missing.message.starts_with("variable TOKEN: "));
        let unknown = fixture
            .variables()
            .delete(EnvironmentVariableDeleteParams {
                environment_id: ENVIRONMENT.to_owned(),
                name: "TOKEN".to_owned(),
            })
            .await
            .expect_err("no such variable");
        assert_eq!(unknown.kind, AgentApiErrorKind::NotFound);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_deleted_variable_is_returned_and_gone() {
        let fixture = Fixture::new().await;
        fixture
            .put(vec![("A", plain("1")), ("B", plain("2"))])
            .await
            .expect("put");
        let deleted = fixture
            .variables()
            .delete(EnvironmentVariableDeleteParams {
                environment_id: ENVIRONMENT.to_owned(),
                name: "A".to_owned(),
            })
            .await
            .expect("delete")
            .variable;
        assert_eq!(deleted.name, "A");
        let names: Vec<_> = fixture
            .list()
            .await
            .into_iter()
            .map(|variable| variable.name)
            .collect();
        assert_eq!(names, ["B"]);
    }

    #[test]
    fn a_credential_that_may_not_leave_the_runtime_is_refused() {
        let brokered = CreateCredentialRecord {
            exposure: CredentialExposure::Brokered,
            ..credential("cred_repo")
        }
        .into_record();
        let error = credential_source(&brokered, UNIVERSE).expect_err("brokered");
        assert_eq!(error.kind, AgentApiErrorKind::Rejected);
        assert_eq!(
            error.message,
            EnvironmentVariableSourceRefusal::BrokeredCredential {
                credential_id: CredentialId::new("cred_repo"),
            }
            .to_string()
        );

        let revoked = CreateCredentialRecord {
            status: CredentialStatus::Revoked,
            ..credential("cred_repo")
        }
        .into_record();
        let error = credential_source(&revoked, UNIVERSE).expect_err("revoked");
        assert_eq!(error.kind, AgentApiErrorKind::Rejected);
    }

    #[test]
    fn only_the_key_of_a_model_provider_that_allows_it_can_be_used() {
        assert_eq!(
            provider_key_source(&model_provider(), UNIVERSE).expect("a model API key"),
            EnvironmentVariableSource::ProviderKey {
                provider_id: CredentialProviderId::new("model:openai"),
                vault_id: UNIVERSE,
            }
        );
        let mut waiting = model_provider();
        waiting.credential_secret = None;
        assert!(provider_key_source(&waiting, UNIVERSE).is_ok());

        let mut kept = model_provider();
        kept.bindable = false;
        let github = provider(
            "github",
            CredentialProviderConfig::GitHubApp(GitHubAppConfig {
                app_id: "12345".to_owned(),
                api_base_url: ::credentials::DEFAULT_GITHUB_API_BASE_URL.to_owned(),
            }),
        );
        let mut disabled = model_provider();
        disabled.status = CredentialProviderStatus::Disabled;
        for refused in [kept, github, disabled] {
            let error = provider_key_source(&refused, UNIVERSE).expect_err("refused");
            assert_eq!(error.kind, AgentApiErrorKind::Rejected);
        }
    }
}
