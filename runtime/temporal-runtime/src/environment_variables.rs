//! What the commands of an environment receive from its variables.
//!
//! Everything that runs on the machine for a session gets the variables of
//! the environment: commands, MCP servers and installed agents. They
//! are read again for every start, so a change applies to the next one.
//!
//! One secret that cannot be delivered is left out and reported, and the
//! command runs. Only a list of variables that cannot be read at all stops
//! it, because nobody could say what is missing then.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use async_trait::async_trait;
use credentials::{
    CredentialBrokerError, CredentialProviderConfig, CredentialProviderKind, CredentialRecord,
    CredentialRegistryError, CredentialStatus, DEFAULT_GITHUB_API_BASE_URL, TokenAudience,
};
use environment_protocol::{
    bytes::SecretString,
    data::{
        exec::CommandSpec,
        handshake::InitializeResponse,
        platform::OperatingSystem,
        secret::{SecretDelivery, SecretVariable},
        server::StartServerParams,
    },
};
use environments::{
    EnvironmentId, EnvironmentVariableDelivery, EnvironmentVariableRecord,
    EnvironmentVariableSource, EnvironmentVariableStore,
};
use futures::{
    FutureExt as _, StreamExt as _,
    future::{BoxFuture, Shared},
};
use store_pg::PgStore;
use thiserror::Error;
use tokio::time::Instant;
use tools::environment::{
    EnvironmentToolContext,
    process::{
        ContinueProcessRequest, ProcessError, ProcessExecResult, ProcessExecutor, ProcessOutput,
        ProcessRequest,
    },
    variables::MissingVariable,
};

use crate::{
    credential_vaults::VaultDirectory,
    environments::variable_sources::{credential_problem, provider_problem},
};

/// Most secrets of one start that are read at the same time.
const CONCURRENT_SOURCES: usize = 8;
/// The waits before a secret that failed for the moment is tried again.
const RETRY_DELAYS: [Duration; 2] = [Duration::from_millis(500), Duration::from_millis(1_500)];
/// How long a start waits for one secret, retries included. The clients of
/// token endpoints wait longer on their own.
const SOURCE_DEADLINE: Duration = Duration::from_secs(10);
/// Longest variable that Linux accepts, with its name. One that is longer
/// fails the whole command.
const LONGEST_VARIABLE_BYTES: usize = 128 * 1024;

/// What a daemon can do with variables.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct VariableTarget {
    /// The system does not tell names apart by case.
    windows: bool,
    /// It delivers a secret as a file.
    secret_files: bool,
}

impl From<&InitializeResponse> for VariableTarget {
    fn from(handshake: &InitializeResponse) -> Self {
        Self {
            windows: handshake.platform.os == OperatingSystem::Windows,
            secret_files: handshake
                .capabilities
                .secrets
                .as_ref()
                .is_some_and(|secrets| secrets.file),
        }
    }
}

/// Which secrets of an environment one start receives. Plain values are not a
/// matter of choice.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SecretChoice {
    All,
    Only(BTreeSet<String>),
}

/// What one start receives.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ResolvedVariables {
    pub(crate) env: BTreeMap<String, String>,
    pub(crate) secret_env: BTreeMap<String, SecretVariable>,
    /// The names of all variables delivered as files, also of those left out
    /// here. `None` for a daemon without files.
    pub(crate) secret_files: Option<Vec<String>>,
    /// What is left out, and why.
    pub(crate) missing: Vec<MissingVariable>,
}

impl ResolvedVariables {
    /// Adds the variables to the start of a server and returns what it goes
    /// without.
    pub(crate) fn add_to_server(self, params: &mut StartServerParams) -> Vec<MissingVariable> {
        params.env.extend(self.env);
        params.secret_env.extend(self.secret_env);
        params.secret_files = self.secret_files;
        self.missing
    }

    /// Adds the variables to a command and returns what it goes without.
    pub(crate) fn add_to_command(self, command: &mut CommandSpec) -> Vec<MissingVariable> {
        command.env.extend(self.env);
        command.secret_env.extend(self.secret_env);
        command.secret_files = self.secret_files;
        self.missing
    }

    /// The same for a command of a session.
    fn add_to_process(self, request: &mut ProcessRequest) -> Vec<MissingVariable> {
        request.env.extend(self.env);
        request.secret_env.extend(self.secret_env);
        request.secret_files = self.secret_files;
        self.missing
    }
}

/// The names of the missing variables with their reasons, for an error or a
/// log: ` (started without JIRA_TOKEN: credential jira has expired)`. Empty
/// when nothing is missing.
pub(crate) fn missing_suffix(missing: &[MissingVariable]) -> String {
    if missing.is_empty() {
        return String::new();
    }
    let listed = missing
        .iter()
        .map(|variable| format!("{}: {}", variable.name, variable.reason))
        .collect::<Vec<_>>()
        .join("; ");
    format!(" (started without {listed})")
}

#[derive(Clone, Debug, Error)]
#[error("the variables of environment {environment_id} could not be read: {message}")]
pub(crate) struct EnvironmentVariablesError {
    environment_id: EnvironmentId,
    message: String,
}

/// A secret, and where it may be sent if its owner said so.
#[derive(Clone)]
struct ResolvedSecret {
    value: SecretString,
    audience: Vec<String>,
}

/// Why a secret could not be read.
struct SourceFailure {
    /// Names the credential or provider and never holds a secret, also none
    /// that a remote service put in its answer.
    reason: String,
    temporary: bool,
}

impl SourceFailure {
    fn permanent(reason: String) -> Self {
        Self {
            reason,
            temporary: false,
        }
    }

    fn temporary(reason: String) -> Self {
        Self {
            reason,
            temporary: true,
        }
    }
}

/// Reads of a secret that outlived the start that wanted it. A renewal holds
/// a database connection while it waits for its turn, so a service that hangs
/// must not collect one more of them with every command.
#[derive(Clone, Default)]
struct UnfinishedReads(
    Arc<Mutex<BTreeMap<EnvironmentVariableSource, Shared<BoxFuture<'static, ()>>>>>,
);

impl UnfinishedReads {
    fn add(&self, source: &EnvironmentVariableSource, read: BoxFuture<'static, ()>) {
        self.lock().insert(source.clone(), read.shared());
    }

    /// Waits until none is left for this source.
    async fn wait(&self, source: &EnvironmentVariableSource) {
        loop {
            let Some(read) = self.lock().get(source).cloned() else {
                return;
            };
            read.clone().await;
            let mut reads = self.lock();
            if reads.get(source).is_some_and(|other| other.ptr_eq(&read)) {
                reads.remove(source);
            }
        }
    }

    fn lock(
        &self,
    ) -> std::sync::MutexGuard<
        '_,
        BTreeMap<EnvironmentVariableSource, Shared<BoxFuture<'static, ()>>>,
    > {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Resolves the variables of an environment to the values its commands
/// receive. Variables belong to the universe; each secret one names the vault
/// of its credential or provider, which serves it.
#[derive(Clone)]
pub(crate) struct EnvironmentVariableResolver {
    variables: Arc<dyn EnvironmentVariableStore>,
    vaults: Arc<dyn VaultDirectory>,
    unfinished: UnfinishedReads,
}

impl EnvironmentVariableResolver {
    pub(crate) fn new(
        variables: Arc<dyn EnvironmentVariableStore>,
        vaults: Arc<dyn VaultDirectory>,
    ) -> Self {
        Self {
            variables,
            vaults,
            unfinished: UnfinishedReads::default(),
        }
    }

    pub(crate) fn from_pg_store(store: Arc<PgStore>, vaults: Arc<dyn VaultDirectory>) -> Self {
        Self::new(store, vaults)
    }

    /// The variables for one start that sets `own` itself. What it sets
    /// itself counts, so a variable of the same name is skipped.
    pub(crate) async fn resolve(
        &self,
        environment_id: &EnvironmentId,
        target: VariableTarget,
        own: &BTreeMap<String, String>,
    ) -> Result<ResolvedVariables, EnvironmentVariablesError> {
        self.resolve_with(environment_id, target, own, &SecretChoice::All)
            .await
    }

    /// [`Self::resolve`] with only some of the secrets. Nothing reads the others.
    pub(crate) async fn resolve_with(
        &self,
        environment_id: &EnvironmentId,
        target: VariableTarget,
        own: &BTreeMap<String, String>,
        choice: &SecretChoice,
    ) -> Result<ResolvedVariables, EnvironmentVariablesError> {
        let variables = self
            .variables
            .list_variables(environment_id)
            .await
            .map_err(|error| EnvironmentVariablesError {
                environment_id: environment_id.clone(),
                message: error.to_string(),
            })?;
        let same_name = |one: &str, other: &str| {
            one == other || (target.windows && one.eq_ignore_ascii_case(other))
        };
        let sets_itself = |name: &str| own.keys().any(|other| same_name(other, name));
        let chosen = |variable: &EnvironmentVariableRecord| match choice {
            SecretChoice::Only(names) if variable.source.is_secret() => {
                names.iter().any(|name| same_name(name, &variable.name))
            }
            _ => true,
        };
        let deliverable = |variable: &EnvironmentVariableRecord| {
            variable.delivery != EnvironmentVariableDelivery::File || target.secret_files
        };

        let mut sources: Vec<_> = variables
            .iter()
            .filter(|variable| variable.source.is_secret() && deliverable(variable))
            .filter(|variable| chosen(variable))
            .filter(|variable| !sets_itself(&variable.name))
            .map(|variable| variable.source.clone())
            .collect();
        sources.sort();
        sources.dedup();
        let secrets: BTreeMap<_, _> = futures::stream::iter(sources)
            .map(|source| async move {
                let secret = self.read_with_retries(&source, environment_id).await;
                (source, secret)
            })
            .buffer_unordered(CONCURRENT_SOURCES)
            .collect()
            .await;

        let secret_files = target.secret_files.then(|| {
            variables
                .iter()
                .filter(|variable| variable.delivery == EnvironmentVariableDelivery::File)
                .map(|variable| variable.name.clone())
                .collect::<Vec<_>>()
        });
        let mut resolved = ResolvedVariables {
            secret_files,
            ..ResolvedVariables::default()
        };
        for variable in &variables {
            if sets_itself(&variable.name) || !chosen(variable) {
                continue;
            }
            if !deliverable(variable) {
                resolved.missing.push(MissingVariable::new(
                    &variable.name,
                    "the daemon of this environment does not have the ability secrets.file, which writes a variable to a file; it needs an update",
                ));
                continue;
            }
            resolved.add(variable, secrets.get(&variable.source));
        }
        if let SecretChoice::Only(names) = choice {
            for name in names {
                let known = variables
                    .iter()
                    .any(|variable| same_name(name, &variable.name));
                if !known && !sets_itself(name) {
                    resolved.missing.push(MissingVariable::new(
                        name,
                        "the environment has no variable of this name",
                    ));
                }
            }
        }
        Ok(resolved)
    }

    /// Reads one secret, again if it failed only for the moment. The error is
    /// the reason that is reported.
    async fn read_with_retries(
        &self,
        source: &EnvironmentVariableSource,
        environment_id: &EnvironmentId,
    ) -> Result<ResolvedSecret, String> {
        let deadline = Instant::now() + SOURCE_DEADLINE;
        let too_slow = || format!("{} could not be read in time", source_label(source));
        let mut delays = RETRY_DELAYS.into_iter();
        loop {
            tokio::time::timeout_at(deadline, self.unfinished.wait(source))
                .await
                .map_err(|_| too_slow())?;
            // On its own, so that it ends also when nobody waits any more: a
            // renewal that is dropped between the answer and the store loses
            // the only valid refresh token.
            let mut attempt = tokio::spawn({
                let resolver = self.clone();
                let source = source.clone();
                let environment_id = environment_id.clone();
                async move { resolver.read_source(&source, &environment_id).await }
            });
            let failure = match tokio::time::timeout_at(deadline, &mut attempt).await {
                Ok(Ok(Ok(secret))) => return Ok(secret),
                Ok(Ok(Err(failure))) => failure,
                Ok(Err(_)) => {
                    SourceFailure::permanent(format!("{} could not be read", source_label(source)))
                }
                Err(_) => {
                    self.unfinished.add(source, attempt.map(drop).boxed());
                    return Err(too_slow());
                }
            };
            if !failure.temporary {
                return Err(failure.reason);
            }
            match delays.next() {
                Some(delay) if Instant::now() + delay < deadline => {
                    tokio::time::sleep(delay).await;
                }
                _ => return Err(failure.reason),
            }
        }
    }

    /// Reads one source as it is stored now. The rules for what a variable
    /// may hold are checked again here: one that was set before a rule
    /// existed is refused, and no later change of a record routes a secret to
    /// a machine that the rules keep in the runtime.
    async fn read_source(
        &self,
        source: &EnvironmentVariableSource,
        environment_id: &EnvironmentId,
    ) -> Result<ResolvedSecret, SourceFailure> {
        let label = source_label(source);
        match source {
            EnvironmentVariableSource::Value { value } => Ok(ResolvedSecret {
                value: SecretString::new(value),
                audience: Vec::new(),
            }),
            EnvironmentVariableSource::Credential {
                credential_id,
                vault_id,
            } => {
                let vault = self.vaults.vault(*vault_id);
                let credential = vault
                    .credentials()
                    .read_credential(credential_id)
                    .await
                    .map_err(|error| registry_failure(&label, error))?;
                if let Some(problem) = credential_problem(&credential, crate::bots::now_ms()) {
                    return Err(SourceFailure::permanent(problem));
                }
                let audience = token_audience_for_credential(&credential, environment_id);
                let value = vault
                    .broker()
                    .bearer_token(credential_id, &audience)
                    .await
                    .map_err(|error| broker_failure(&credential, error))?;
                Ok(ResolvedSecret {
                    value: SecretString::new(value.expose()),
                    audience: credential.audience.into_iter().collect(),
                })
            }
            EnvironmentVariableSource::ProviderKey {
                provider_id,
                vault_id,
            } => {
                let vault = self.vaults.vault(*vault_id);
                let provider = vault
                    .providers()
                    .read_credential_provider(provider_id)
                    .await
                    .map_err(|error| registry_failure(&label, error))?;
                if let Some(problem) = provider_problem(&provider) {
                    return Err(SourceFailure::permanent(problem));
                }
                let Some(secret_id) = &provider.credential_secret else {
                    return Err(SourceFailure::permanent(format!("{label} has no API key")));
                };
                let (_, value) = vault
                    .secrets()
                    .read_secret(secret_id)
                    .await
                    .map_err(|error| registry_failure(&label, error))?;
                Ok(ResolvedSecret {
                    value: SecretString::new(value.expose()),
                    // A provider without its own endpoint uses the usual one
                    // of its kind, which the record does not name.
                    audience: match provider.config {
                        CredentialProviderConfig::ModelApiKey(config) => config
                            .endpoint
                            .map(|endpoint| endpoint.base_url)
                            .into_iter()
                            .collect(),
                        _ => Vec::new(),
                    },
                })
            }
        }
    }

    /// Lets every process that starts through `context` receive the
    /// variables of its environment.
    pub(crate) fn wrap_context(
        &self,
        mut context: EnvironmentToolContext,
        environment_id: EnvironmentId,
        target: VariableTarget,
    ) -> EnvironmentToolContext {
        let variables = CommandVariables {
            resolver: self.clone(),
            environment_id,
            target,
        };
        if let Some(inner) = context.process.take() {
            context.process = Some(Arc::new(VariableProcessExecutor { inner, variables }));
        }
        context
    }
}

impl ResolvedVariables {
    fn add(
        &mut self,
        variable: &EnvironmentVariableRecord,
        secret: Option<&Result<ResolvedSecret, String>>,
    ) {
        let name = &variable.name;
        let delivery = match variable.delivery {
            EnvironmentVariableDelivery::Value => SecretDelivery::Value,
            EnvironmentVariableDelivery::File if variable.source.is_secret() => {
                SecretDelivery::File
            }
            EnvironmentVariableDelivery::File => SecretDelivery::PlainFile,
        };
        let secret = match (&variable.source, secret) {
            (EnvironmentVariableSource::Value { value }, _) => {
                if delivery == SecretDelivery::Value {
                    self.env.insert(name.clone(), value.clone());
                    return;
                }
                ResolvedSecret {
                    value: SecretString::new(value),
                    audience: Vec::new(),
                }
            }
            (_, Some(Ok(secret))) => secret.clone(),
            (source, failed) => {
                let reason = match failed {
                    Some(Err(reason)) => reason.clone(),
                    _ => format!("{} was not read", source_label(source)),
                };
                self.missing.push(MissingVariable::new(name, reason));
                return;
            }
        };
        // The daemon or the system would refuse the whole command. A file can
        // hold anything.
        let content = secret.value.expose();
        let problem = if variable.delivery == EnvironmentVariableDelivery::File {
            None
        } else if content.contains('\0') {
            Some("contains a NUL character, which only a file can hold")
        } else if name.len() + content.len() + 2 > LONGEST_VARIABLE_BYTES {
            Some("is too large for a variable; deliver it as a file")
        } else {
            None
        };
        if let Some(problem) = problem {
            self.missing.push(MissingVariable::new(
                name,
                format!("{} {problem}", source_label(&variable.source)),
            ));
            return;
        }
        self.secret_env.insert(
            name.clone(),
            SecretVariable {
                value: secret.value,
                delivery,
                encoding: None,
                audience: secret.audience,
            },
        );
    }
}

fn source_label(source: &EnvironmentVariableSource) -> String {
    match source {
        EnvironmentVariableSource::Value { .. } => "its value".to_owned(),
        EnvironmentVariableSource::Credential { credential_id, .. } => {
            format!("credential {credential_id}")
        }
        EnvironmentVariableSource::ProviderKey { provider_id, .. } => {
            let id = provider_id.as_str();
            format!("model provider {}", id.strip_prefix("model:").unwrap_or(id))
        }
    }
}

fn registry_failure(label: &str, error: CredentialRegistryError) -> SourceFailure {
    match error {
        CredentialRegistryError::CredentialNotFound { .. }
        | CredentialRegistryError::ProviderNotFound { .. } => {
            SourceFailure::permanent(format!("{label} no longer exists"))
        }
        CredentialRegistryError::SecretNotFound { .. } => {
            SourceFailure::permanent(format!("the stored value of {label} is gone"))
        }
        error => {
            tracing::warn!(source = %label, %error, "could not read the source of an environment variable");
            let reason = format!("{label} could not be read right now");
            if matches!(error, CredentialRegistryError::Store { .. }) {
                SourceFailure::temporary(reason)
            } else {
                SourceFailure::permanent(reason)
            }
        }
    }
}

/// The reason for an error of the token broker. An error can quote what a
/// remote service answered. That goes to the log and never to a machine's
/// users or an agent.
fn broker_failure(credential: &CredentialRecord, error: CredentialBrokerError) -> SourceFailure {
    let id = &credential.credential_id;
    let reason = match &error {
        CredentialBrokerError::CredentialNotFound { .. } => {
            format!("credential {id} no longer exists")
        }
        CredentialBrokerError::CredentialNotActive { status, .. } => {
            status_problem(credential, *status)
        }
        CredentialBrokerError::CredentialExpired { .. } => format!("credential {id} has expired"),
        CredentialBrokerError::ValueNotSet { .. } => format!("credential {id} has no value yet"),
        CredentialBrokerError::SecretMissing { .. } => {
            format!("the stored value of credential {id} is gone")
        }
        CredentialBrokerError::AudienceMismatch { .. } => {
            format!("credential {id} may not be used here")
        }
        CredentialBrokerError::RefreshFailed {
            temporary: true, ..
        } => format!("credential {id} could not be renewed: its sign-in service did not answer"),
        CredentialBrokerError::RefreshFailed { .. } => {
            format!("credential {id} could not be renewed")
        }
        CredentialBrokerError::MintFailed {
            temporary: true, ..
        } => format!("credential {id} got no token: GitHub did not answer"),
        CredentialBrokerError::MintFailed { .. } => {
            format!("credential {id} got no token from GitHub")
        }
        CredentialBrokerError::SourceNotConfigured { .. } => {
            format!("nothing on this runtime can get a token for credential {id}")
        }
        CredentialBrokerError::Store { .. } => {
            format!("credential {id} could not be read right now")
        }
    };
    if matches!(
        error,
        CredentialBrokerError::RefreshFailed { .. }
            | CredentialBrokerError::MintFailed { .. }
            | CredentialBrokerError::Store { .. }
    ) {
        tracing::warn!(credential_id = %id, %error, "no token for an environment variable");
    }
    SourceFailure {
        reason,
        temporary: error.is_temporary(),
    }
}

/// The words of [`credential_problem`] for a status that the broker found or
/// set after the record was read.
fn status_problem(credential: &CredentialRecord, status: CredentialStatus) -> String {
    let current = CredentialRecord {
        status,
        ..credential.clone()
    };
    credential_problem(&current, crate::bots::now_ms())
        .unwrap_or_else(|| format!("credential {} is not active", credential.credential_id))
}

fn token_audience_for_credential(
    credential: &CredentialRecord,
    environment_id: &EnvironmentId,
) -> TokenAudience {
    let audience = credential.audience.clone();
    match credential.provider_kind {
        CredentialProviderKind::GitHubApp => TokenAudience::GitHubApi(
            audience.unwrap_or_else(|| DEFAULT_GITHUB_API_BASE_URL.to_owned()),
        ),
        CredentialProviderKind::ModelOAuth => TokenAudience::ModelProvider(
            audience.unwrap_or_else(|| format!("model:{}", credential.provider_id)),
        ),
        _ => TokenAudience::McpResource(
            audience.unwrap_or_else(|| format!("environment:{}", environment_id.as_str())),
        ),
    }
}

/// The variables of one environment, for whatever starts on it.
#[derive(Clone)]
struct CommandVariables {
    resolver: EnvironmentVariableResolver,
    environment_id: EnvironmentId,
    target: VariableTarget,
}

struct VariableProcessExecutor {
    inner: Arc<dyn ProcessExecutor>,
    variables: CommandVariables,
}

#[async_trait]
impl ProcessExecutor for VariableProcessExecutor {
    async fn run_process(&self, mut request: ProcessRequest) -> ProcessExecResult<ProcessOutput> {
        let CommandVariables {
            resolver,
            environment_id,
            target,
        } = &self.variables;
        let missing = resolver
            .resolve(environment_id, *target, &request.env)
            .await
            .map_err(|error| ProcessError::Failed {
                message: error.to_string(),
            })?
            .add_to_process(&mut request);
        let mut output = self.inner.run_process(request).await?;
        output.missing_variables = missing;
        Ok(output)
    }

    async fn continue_process(
        &self,
        request: ContinueProcessRequest,
    ) -> ProcessExecResult<ProcessOutput> {
        self.inner.continue_process(request).await
    }
}

#[cfg(test)]
pub(crate) mod tests;
