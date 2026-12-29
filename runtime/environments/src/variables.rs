//! Variables of an environment: settings and secrets that every command on
//! the machine receives.
//!
//! They belong to the machine and never to a session or an agent: commands
//! run as one user and share their files, so a finer rule would only look
//! like one.

use super::*;
use environment_protocol::data::secret::is_windows_device;

/// Most variables of one environment.
pub const MAX_ENVIRONMENT_VARIABLES: usize = 500;

/// Longest plain value in bytes. Larger content belongs in a file.
pub const MAX_VARIABLE_VALUE_BYTES: usize = 32 * 1024;

/// Longest description of a variable or a network destination in bytes.
pub const MAX_DESCRIPTION_BYTES: usize = 1_000;

/// Names Lightspeed and the daemon use themselves, or without which no
/// command runs.
const RESERVED_NAMES: [&str; 2] = ["PATH", "HOME"];
const RESERVED_PREFIX: &str = "LIGHTSPEED_";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvironmentVariableRecord {
    pub environment_id: EnvironmentId,
    pub name: String,
    pub source: EnvironmentVariableSource,
    pub delivery: EnvironmentVariableDelivery,
    pub description: Option<String>,
    /// Caller metadata only.
    pub metadata: BTreeMap<String, String>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

impl EnvironmentVariableRecord {
    pub fn validate(&self) -> Result<(), EnvironmentRegistryError> {
        validate_variable_name(&self.name)?;
        validate_timestamps(self.created_at_ms, self.updated_at_ms)
    }
}

/// What a caller sets for one variable.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvironmentVariableDraft {
    pub source: EnvironmentVariableSource,
    pub delivery: EnvironmentVariableDelivery,
    pub description: Option<String>,
    pub metadata: BTreeMap<String, String>,
}

impl EnvironmentVariableDraft {
    pub fn validate(&self, name: &str) -> Result<(), EnvironmentRegistryError> {
        validate_settable_variable_name(name)?;
        // The runtime need not know a machine's system to set a variable, and
        // one name that cannot be a file would stop every command there.
        if self.delivery == EnvironmentVariableDelivery::File && is_windows_device(name) {
            return invalid(format!(
                "{name} cannot be delivered as a file, because Windows reserves that name for a device; choose another name"
            ));
        }
        if let EnvironmentVariableSource::Value { value } = &self.source {
            if value.len() > MAX_VARIABLE_VALUE_BYTES {
                return invalid(format!(
                    "the value of {name} is {} bytes; the maximum is {MAX_VARIABLE_VALUE_BYTES}",
                    value.len()
                ));
            }
            if value.contains('\0') {
                return invalid(format!("the value of {name} contains a NUL character"));
            }
        }
        validate_description(name, self.description.as_deref())?;
        validate_caller_metadata(&self.metadata)
            .map_err(|error| invalid_error(format!("metadata of {name}: {error}")))
    }

    fn into_record(
        self,
        environment_id: &EnvironmentId,
        name: String,
        existing: Option<&EnvironmentVariableRecord>,
        at_ms: i64,
    ) -> EnvironmentVariableRecord {
        EnvironmentVariableRecord {
            environment_id: environment_id.clone(),
            name,
            source: self.source,
            delivery: self.delivery,
            description: self.description,
            metadata: self.metadata,
            created_at_ms: existing.map_or(at_ms, |record| record.created_at_ms),
            updated_at_ms: existing.map_or(at_ms, |record| record.updated_at_ms.max(at_ms)),
        }
    }
}

/// Set variables of one environment, all or none of them. Variables that are
/// not named stay as they are.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PutEnvironmentVariables {
    pub environment_id: EnvironmentId,
    pub variables: BTreeMap<String, EnvironmentVariableDraft>,
    /// Refuse a name that exists already.
    pub create_only: bool,
    pub at_ms: i64,
}

impl PutEnvironmentVariables {
    /// The records to write, given everything the environment has.
    pub fn records(
        self,
        existing: &[EnvironmentVariableRecord],
    ) -> Result<Vec<EnvironmentVariableRecord>, EnvironmentRegistryError> {
        validate_nonnegative_i64(self.at_ms, "at_ms")?;
        // Windows does not tell names apart by case, and the runtime need not
        // know a machine's system to set a variable. So no machine has two.
        let mut known: BTreeMap<String, &str> = existing
            .iter()
            .map(|record| (record.name.to_ascii_uppercase(), record.name.as_str()))
            .collect();
        for (name, draft) in &self.variables {
            draft.validate(name)?;
            match known.insert(name.to_ascii_uppercase(), name) {
                Some(other) if other != name => {
                    return invalid(format!(
                        "the variables {other} and {name} differ only in upper and lower case, which not every system tells apart"
                    ));
                }
                Some(_) if self.create_only => {
                    return Err(EnvironmentRegistryError::AlreadyExists {
                        kind: "environment_variable",
                        id: format!("{}/{name}", self.environment_id),
                    });
                }
                _ => {}
            }
        }
        if known.len() > MAX_ENVIRONMENT_VARIABLES {
            return invalid(format!(
                "an environment has at most {MAX_ENVIRONMENT_VARIABLES} variables"
            ));
        }
        Ok(self
            .variables
            .into_iter()
            .map(|(name, draft)| {
                let previous = existing.iter().find(|record| record.name == name);
                draft.into_record(&self.environment_id, name, previous, self.at_ms)
            })
            .collect())
    }
}

/// Where the content of a variable comes from.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum EnvironmentVariableSource {
    /// A plain setting, readable by everyone who can read the environment.
    Value { value: String },
    /// A retrievable credential; the broker mints or returns its token for
    /// the machine's commands.
    Credential {
        credential_id: CredentialId,
        /// The vault holding the credential, one of the universe's vaults.
        vault_id: Uuid,
    },
    /// The stored API key of a model API key provider.
    ProviderKey {
        provider_id: CredentialProviderId,
        /// The vault holding the provider, one of the universe's vaults.
        vault_id: Uuid,
    },
}

impl EnvironmentVariableSource {
    /// The vault a secret is read from; `None` for a plain value.
    pub fn vault_id(&self) -> Option<Uuid> {
        match self {
            Self::Value { .. } => None,
            Self::Credential { vault_id, .. } | Self::ProviderKey { vault_id, .. } => {
                Some(*vault_id)
            }
        }
    }

    pub fn is_secret(&self) -> bool {
        self.vault_id().is_some()
    }
}

/// How a program gets the content.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EnvironmentVariableDelivery {
    /// The variable holds it.
    #[default]
    Value,
    /// The variable holds the path of a private file with it.
    File,
}

impl EnvironmentVariableDelivery {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Value => "value",
            Self::File => "file",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        [Self::Value, Self::File]
            .into_iter()
            .find(|delivery| delivery.as_str() == value)
    }
}

/// Why a credential source may not supply a variable of an environment.
///
/// The value of a variable is handed to the commands of the machine in plain
/// form, so setting one is a way to read a credential. The sources that may
/// be used are therefore the ones whose plain value is already meant to leave
/// the runtime: retrievable credentials, and the API key of a model provider.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum EnvironmentVariableSourceRefusal {
    #[error(
        "credential {credential_id} is brokered, so its value never leaves the runtime and no variable can hold it; create a credential with retrievable exposure and use that one"
    )]
    BrokeredCredential { credential_id: CredentialId },

    #[error(
        "provider {provider_id} is a GitHub App, whose private key no variable can hold; use a retrievable GitHub App installation credential instead, which supplies a short-lived installation token"
    )]
    GitHubAppProvider { provider_id: CredentialProviderId },

    #[error(
        "provider {provider_id} is not a model API key provider; only the stored API key of a model provider can be used in a variable"
    )]
    NotModelApiKeyProvider { provider_id: CredentialProviderId },

    #[error(
        "provider {provider_id} does not allow its API key on machines; whoever manages its vault can make it bindable"
    )]
    ProviderNotBindable { provider_id: CredentialProviderId },
}

/// A credential may supply a variable only when it is retrievable. Checked
/// when the variable is set and again each time it is resolved, so one that
/// predates the rule is refused too.
pub fn require_bindable_credential(
    credential_id: &CredentialId,
    exposure: CredentialExposure,
) -> Result<(), EnvironmentVariableSourceRefusal> {
    match exposure {
        CredentialExposure::Retrievable => Ok(()),
        CredentialExposure::Brokered => Err(EnvironmentVariableSourceRefusal::BrokeredCredential {
            credential_id: credential_id.clone(),
        }),
    }
}

/// A provider's stored credential may supply a variable only when the
/// provider is a model API key provider. This is the one source whose plain
/// value reaches a machine without a retrievable credential: the key exists
/// to call the model provider, and commands on the machine make the same
/// calls. Any other provider credential is long-lived authority to mint
/// tokens (a GitHub App private key) and stays in the runtime.
///
/// The provider must also be `bindable`: whoever manages a shared vault
/// decides whether its keys reach the machines of the universes that have
/// it.
pub fn require_bindable_provider(
    provider_id: &CredentialProviderId,
    provider_kind: CredentialProviderKind,
    bindable: bool,
) -> Result<(), EnvironmentVariableSourceRefusal> {
    let provider_id = provider_id.clone();
    match provider_kind {
        CredentialProviderKind::ModelApiKey if bindable => Ok(()),
        CredentialProviderKind::ModelApiKey => {
            Err(EnvironmentVariableSourceRefusal::ProviderNotBindable { provider_id })
        }
        CredentialProviderKind::GitHubApp => {
            Err(EnvironmentVariableSourceRefusal::GitHubAppProvider { provider_id })
        }
        CredentialProviderKind::StaticToken
        | CredentialProviderKind::McpOAuth
        | CredentialProviderKind::CustomOAuth
        | CredentialProviderKind::ModelOAuth
        | CredentialProviderKind::ModelEndpoint => {
            Err(EnvironmentVariableSourceRefusal::NotModelApiKeyProvider { provider_id })
        }
    }
}

/// A variable name that a stored row may have: a letter or underscore, then
/// letters, digits and underscores, at most 128 bytes.
fn validate_variable_name(name: &str) -> Result<(), EnvironmentRegistryError> {
    let grammar = name
        .bytes()
        .all(|byte| byte == b'_' || byte.is_ascii_alphanumeric())
        && name
            .bytes()
            .next()
            .is_some_and(|first| !first.is_ascii_digit());
    if !grammar || name.len() > 128 {
        return invalid(format!(
            "{name:?} is not a variable name: it starts with a letter or an underscore, and contains only letters, digits and underscores, at most 128 of them"
        ));
    }
    Ok(())
}

/// A name a caller may set: valid and not reserved, in any case.
pub fn validate_settable_variable_name(name: &str) -> Result<(), EnvironmentRegistryError> {
    validate_variable_name(name)?;
    let upper = name.to_ascii_uppercase();
    if RESERVED_NAMES.contains(&upper.as_str()) || upper.starts_with(RESERVED_PREFIX) {
        return invalid(format!(
            "{name} is reserved: PATH, HOME and names starting with {RESERVED_PREFIX} cannot be set, because a wrong value would break every command"
        ));
    }
    Ok(())
}

pub(crate) fn validate_description(
    name: &str,
    description: Option<&str>,
) -> Result<(), EnvironmentRegistryError> {
    let Some(description) = description else {
        return Ok(());
    };
    if description.trim().is_empty()
        || description.len() > MAX_DESCRIPTION_BYTES
        || description
            .chars()
            .any(|character| character.is_control() && character != '\n')
    {
        return invalid(format!(
            "the description of {name} is 1 to {MAX_DESCRIPTION_BYTES} bytes of text"
        ));
    }
    Ok(())
}

/// A universe's environment variables.
#[async_trait]
pub trait EnvironmentVariableStore: Send + Sync {
    /// The environment must exist and not be closed. Returns what it wrote,
    /// in name order.
    async fn put_variables(
        &self,
        request: PutEnvironmentVariables,
    ) -> Result<Vec<EnvironmentVariableRecord>, EnvironmentRegistryError>;
    /// In name order; empty for an environment that does not exist.
    async fn list_variables(
        &self,
        environment_id: &EnvironmentId,
    ) -> Result<Vec<EnvironmentVariableRecord>, EnvironmentRegistryError>;
    async fn delete_variable(
        &self,
        environment_id: &EnvironmentId,
        name: &str,
    ) -> Result<EnvironmentVariableRecord, EnvironmentRegistryError>;
}
