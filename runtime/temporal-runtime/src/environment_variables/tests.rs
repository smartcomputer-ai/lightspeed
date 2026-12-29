use std::{
    collections::VecDeque,
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use credentials::{
    CreateCredentialProviderRecord, CreateCredentialRecord, CredentialExposure, CredentialId,
    CredentialProviderId, CredentialProviderStatus, CredentialProviderStore, CredentialStore,
    CredentialTokenBroker, ModelApiKeyConfig, ModelEndpointConfig, PutSecretRecord,
    SECRET_KIND_STATIC_TOKEN, SecretId, SecretStore, SecretValue,
};
use environment_protocol::data::{
    handshake::{DataCapabilities, SecretCapabilities},
    platform::PlatformFacts,
};
use environments::{EnvironmentRegistryError, PutEnvironmentVariables};
use tools::environment::process::{ProcessHandle, ProcessStatus, StreamOutput};
use uuid::Uuid;

use super::*;
use crate::credential_vaults::testing::{MemoryVault, MemoryVaults};

/// The universe whose own vault the variables use unless they name another.
const UNIVERSE: Uuid = Uuid::from_u128(1);
const SHARED: Uuid = Uuid::from_u128(10);
const MODEL_PROVIDER: &str = "model:openai";

const LINUX: VariableTarget = VariableTarget {
    windows: false,
    secret_files: true,
};
const WITHOUT_FILES: VariableTarget = VariableTarget {
    windows: false,
    secret_files: false,
};
const WINDOWS: VariableTarget = VariableTarget {
    windows: true,
    secret_files: true,
};

/// Lists fixed variables in name order, or fails.
struct FixedVariables(Option<Vec<EnvironmentVariableRecord>>);

#[async_trait]
impl EnvironmentVariableStore for FixedVariables {
    async fn put_variables(
        &self,
        _request: PutEnvironmentVariables,
    ) -> Result<Vec<EnvironmentVariableRecord>, EnvironmentRegistryError> {
        panic!("test variables are read-only")
    }

    async fn list_variables(
        &self,
        environment_id: &EnvironmentId,
    ) -> Result<Vec<EnvironmentVariableRecord>, EnvironmentRegistryError> {
        let Some(variables) = &self.0 else {
            return Err(EnvironmentRegistryError::Store {
                message: "the database is away".to_owned(),
            });
        };
        let mut variables: Vec<_> = variables
            .iter()
            .filter(|variable| variable.environment_id == *environment_id)
            .cloned()
            .collect();
        variables.sort_by(|left, right| left.name.cmp(&right.name));
        Ok(variables)
    }

    async fn delete_variable(
        &self,
        _environment_id: &EnvironmentId,
        _name: &str,
    ) -> Result<EnvironmentVariableRecord, EnvironmentRegistryError> {
        panic!("test variables are read-only")
    }
}

/// A broker that answers from a script, then with one fixed token. It counts
/// how often it is asked and how many ask at the same time.
struct ScriptedBroker {
    token: String,
    script: Mutex<VecDeque<Result<SecretValue, CredentialBrokerError>>>,
    takes: Duration,
    calls: AtomicUsize,
    running: AtomicUsize,
    most_running: AtomicUsize,
}

impl ScriptedBroker {
    fn new(token: &str) -> Arc<Self> {
        Self::slow(token, Duration::ZERO, [])
    }

    fn slow(
        token: &str,
        takes: Duration,
        failures: impl IntoIterator<Item = CredentialBrokerError>,
    ) -> Arc<Self> {
        Arc::new(Self {
            token: token.to_owned(),
            script: Mutex::new(failures.into_iter().map(Err).collect()),
            takes,
            calls: AtomicUsize::new(0),
            running: AtomicUsize::new(0),
            most_running: AtomicUsize::new(0),
        })
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl CredentialTokenBroker for ScriptedBroker {
    async fn bearer_token(
        &self,
        _credential_id: &CredentialId,
        _audience: &TokenAudience,
    ) -> Result<SecretValue, CredentialBrokerError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let running = self.running.fetch_add(1, Ordering::SeqCst) + 1;
        self.most_running.fetch_max(running, Ordering::SeqCst);
        tokio::time::sleep(self.takes).await;
        self.running.fetch_sub(1, Ordering::SeqCst);
        let scripted = self.script.lock().unwrap().pop_front();
        scripted.unwrap_or_else(|| Ok(SecretValue::new(&self.token)))
    }
}

fn environment() -> EnvironmentId {
    EnvironmentId::new("environment_1")
}

fn variable(name: &str, source: EnvironmentVariableSource) -> EnvironmentVariableRecord {
    EnvironmentVariableRecord {
        environment_id: environment(),
        name: name.to_owned(),
        source,
        delivery: EnvironmentVariableDelivery::Value,
        description: None,
        metadata: BTreeMap::new(),
        created_at_ms: 1,
        updated_at_ms: 1,
    }
}

fn plain(name: &str, value: &str) -> EnvironmentVariableRecord {
    variable(
        name,
        EnvironmentVariableSource::Value {
            value: value.to_owned(),
        },
    )
}

fn secret(name: &str, credential_id: &str) -> EnvironmentVariableRecord {
    secret_in(name, credential_id, UNIVERSE)
}

fn secret_in(name: &str, credential_id: &str, vault_id: Uuid) -> EnvironmentVariableRecord {
    variable(
        name,
        EnvironmentVariableSource::Credential {
            credential_id: CredentialId::new(credential_id),
            vault_id,
        },
    )
}

fn provider_key(name: &str, provider_id: &str, vault_id: Uuid) -> EnvironmentVariableRecord {
    variable(
        name,
        EnvironmentVariableSource::ProviderKey {
            provider_id: CredentialProviderId::new(provider_id),
            vault_id,
        },
    )
}

fn as_file(mut variable: EnvironmentVariableRecord) -> EnvironmentVariableRecord {
    variable.delivery = EnvironmentVariableDelivery::File;
    variable
}

fn static_token(credential_id: &str) -> CreateCredentialRecord {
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
        access_token_secret: Some(SecretId::new(format!("{credential_id}_access"))),
        refresh_token_secret: None,
        oauth_client: None,
        expires_at_ms: None,
        status: CredentialStatus::Active,
        metadata: serde_json::Value::Object(Default::default()),
        created_at_ms: 1,
    }
}

async fn add_credentials(
    vault: &MemoryVault,
    credentials: impl IntoIterator<Item = CreateCredentialRecord>,
) {
    for credential in credentials {
        vault
            .credentials
            .create_credential(credential)
            .await
            .expect("create credential");
    }
}

async fn declare_provider(
    vault: &MemoryVault,
    provider_id: &str,
    config: CredentialProviderConfig,
    key: Option<&str>,
    bindable: Option<bool>,
) {
    let secret_id = SecretId::new("secret_1");
    if let Some(key) = key {
        vault
            .secrets
            .put_secret(PutSecretRecord {
                secret_id: secret_id.clone(),
                secret_kind: SECRET_KIND_STATIC_TOKEN.to_owned(),
                value: SecretValue::new(key),
                created_at_ms: 1,
            })
            .await
            .expect("store secret");
    }
    vault
        .providers
        .create_credential_provider(CreateCredentialProviderRecord {
            provider_id: CredentialProviderId::new(provider_id),
            display_name: None,
            config,
            credential_secret: key.map(|_| secret_id),
            status: CredentialProviderStatus::Active,
            bindable,
            created_at_ms: 1,
        })
        .await
        .expect("create provider");
}

fn model_config() -> CredentialProviderConfig {
    CredentialProviderConfig::ModelApiKey(ModelApiKeyConfig::default())
}

fn resolver(
    vaults: Arc<MemoryVaults>,
    variables: Vec<EnvironmentVariableRecord>,
) -> EnvironmentVariableResolver {
    EnvironmentVariableResolver::new(Arc::new(FixedVariables(Some(variables))), vaults)
}

/// A resolver whose own vault holds `credentials` and answers through `broker`.
async fn brokered(
    broker: Arc<ScriptedBroker>,
    credentials: impl IntoIterator<Item = CreateCredentialRecord>,
    variables: Vec<EnvironmentVariableRecord>,
) -> EnvironmentVariableResolver {
    let vaults = Arc::new(MemoryVaults::new());
    add_credentials(&vaults.memory_with_broker(UNIVERSE, broker), credentials).await;
    resolver(vaults, variables)
}

async fn resolve(
    resolver: &EnvironmentVariableResolver,
    target: VariableTarget,
) -> ResolvedVariables {
    resolver
        .resolve(&environment(), target, &BTreeMap::new())
        .await
        .expect("the variables are listed")
}

fn missing(resolved: &ResolvedVariables) -> Vec<(&str, &str)> {
    resolved
        .missing
        .iter()
        .map(|variable| (variable.name.as_str(), variable.reason.as_str()))
        .collect()
}

/// `OPENAI_API_KEY` from a model provider whose key is `environment-token`.
pub(crate) async fn model_api_key_resolver(
    environment_id: &EnvironmentId,
) -> EnvironmentVariableResolver {
    let vaults = Arc::new(MemoryVaults::new());
    declare_provider(
        &vaults.memory(UNIVERSE),
        MODEL_PROVIDER,
        model_config(),
        Some("environment-token"),
        None,
    )
    .await;
    let mut variable = provider_key("OPENAI_API_KEY", MODEL_PROVIDER, UNIVERSE);
    variable.environment_id = environment_id.clone();
    resolver(vaults, vec![variable])
}

/// The same, but the provider has no key yet.
pub(crate) async fn missing_model_api_key_resolver(
    environment_id: &EnvironmentId,
) -> EnvironmentVariableResolver {
    let vaults = Arc::new(MemoryVaults::new());
    declare_provider(
        &vaults.memory(UNIVERSE),
        MODEL_PROVIDER,
        model_config(),
        None,
        None,
    )
    .await;
    let mut variable = provider_key("OPENAI_API_KEY", MODEL_PROVIDER, UNIVERSE);
    variable.environment_id = environment_id.clone();
    resolver(vaults, vec![variable])
}

/// A resolver that cannot list the variables.
pub(crate) fn unreadable_resolver() -> EnvironmentVariableResolver {
    EnvironmentVariableResolver::new(
        Arc::new(FixedVariables(None)),
        Arc::new(MemoryVaults::new()),
    )
}

#[tokio::test(flavor = "current_thread")]
async fn plain_values_and_secrets_reach_a_command_apart() {
    let broker = ScriptedBroker::new("jira-secret");
    let mut jira = static_token("jira");
    jira.audience = Some("https://jira.example.com".to_owned());
    let resolver = brokered(
        broker.clone(),
        [jira],
        vec![
            plain("AWS_REGION", "eu-west-1"),
            secret("JIRA_TOKEN", "jira"),
        ],
    )
    .await;

    let resolved = resolve(&resolver, LINUX).await;

    assert_eq!(
        resolved.env,
        BTreeMap::from([("AWS_REGION".to_owned(), "eu-west-1".to_owned())])
    );
    assert_eq!(
        resolved.secret_env,
        BTreeMap::from([(
            "JIRA_TOKEN".to_owned(),
            SecretVariable {
                value: "jira-secret".into(),
                delivery: SecretDelivery::Value,
                encoding: None,
                audience: vec!["https://jira.example.com".to_owned()],
            }
        )])
    );
    assert_eq!(resolved.secret_files, Some(Vec::new()));
    assert!(resolved.missing.is_empty());
    assert!(!format!("{resolved:?}").contains("jira-secret"));
}

#[tokio::test(flavor = "current_thread")]
async fn a_provider_key_goes_with_the_address_of_its_endpoint() {
    let vaults = Arc::new(MemoryVaults::new());
    let config = CredentialProviderConfig::ModelApiKey(ModelApiKeyConfig {
        endpoint: Some(ModelEndpointConfig {
            base_url: "https://models.example.com/v1".to_owned(),
            headers: Default::default(),
            api_kinds: vec!["openai:responses".to_owned()],
        }),
    });
    declare_provider(
        &vaults.memory(UNIVERSE),
        MODEL_PROVIDER,
        config,
        Some("provider-secret"),
        None,
    )
    .await;
    let resolver = resolver(
        vaults,
        vec![provider_key("OPENAI_API_KEY", MODEL_PROVIDER, UNIVERSE)],
    );

    let resolved = resolve(&resolver, LINUX).await;

    let key = &resolved.secret_env["OPENAI_API_KEY"];
    assert_eq!(key.value.expose(), "provider-secret");
    assert_eq!(key.audience, ["https://models.example.com/v1"]);
}

#[tokio::test(flavor = "current_thread")]
async fn what_a_command_sets_itself_counts() {
    let broker = ScriptedBroker::new("secret");
    let resolver = brokered(
        broker.clone(),
        [static_token("jira")],
        vec![
            plain("AWS_REGION", "eu-west-1"),
            secret("JIRA_TOKEN", "jira"),
        ],
    )
    .await;
    let own = |names: &[&str]| -> BTreeMap<String, String> {
        names
            .iter()
            .map(|name| ((*name).to_owned(), "own".to_owned()))
            .collect()
    };

    let resolved = resolver
        .resolve(&environment(), LINUX, &own(&["AWS_REGION", "JIRA_TOKEN"]))
        .await
        .unwrap();
    assert!(resolved.env.is_empty() && resolved.secret_env.is_empty());
    assert!(resolved.missing.is_empty());
    assert_eq!(broker.calls(), 0, "a secret that nobody gets is not read");

    // Other systems tell names apart by case, Windows does not.
    let other_case = own(&["aws_region", "Jira_Token"]);
    let linux = resolver
        .resolve(&environment(), LINUX, &other_case)
        .await
        .unwrap();
    assert_eq!((linux.env.len(), linux.secret_env.len()), (1, 1));
    let windows = resolver
        .resolve(&environment(), WINDOWS, &other_case)
        .await
        .unwrap();
    assert!(windows.env.is_empty() && windows.secret_env.is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn a_start_can_choose_its_secrets_and_always_gets_plain_values() {
    let broker = ScriptedBroker::new("secret");
    let mut file = secret("LEDGER_KEY", "jira");
    file.delivery = EnvironmentVariableDelivery::File;
    let resolver = brokered(
        broker.clone(),
        [static_token("jira"), static_token("ledger")],
        vec![
            plain("AWS_REGION", "eu-west-1"),
            secret("JIRA_TOKEN", "jira"),
            file,
            secret("LEDGER_PASSWORD", "ledger"),
        ],
    )
    .await;
    let choose = async |names: &[&str], target| {
        let names = names.iter().map(|name| (*name).to_owned()).collect();
        resolver
            .resolve_with(
                &environment(),
                target,
                &BTreeMap::new(),
                &SecretChoice::Only(names),
            )
            .await
            .unwrap()
    };

    let none = choose(&[], LINUX).await;
    assert_eq!(none.env.len(), 1);
    assert!(none.secret_env.is_empty() && none.missing.is_empty());
    assert_eq!(broker.calls(), 0, "a secret that nobody gets is not read");
    // The daemon removes files that are not named, and others use this one.
    assert_eq!(none.secret_files, Some(vec!["LEDGER_KEY".to_owned()]));

    let one = choose(&["LEDGER_PASSWORD", "AWS_REGION", "TYPO"], LINUX).await;
    assert_eq!(one.env.len(), 1);
    assert_eq!(
        one.secret_env.keys().collect::<Vec<_>>(),
        ["LEDGER_PASSWORD"]
    );
    assert_eq!(broker.calls(), 1);
    assert_eq!(
        missing(&one),
        [("TYPO", "the environment has no variable of this name")]
    );

    let windows = choose(&["ledger_password"], WINDOWS).await;
    assert_eq!(windows.secret_env.len(), 1);
    assert!(windows.missing.is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn one_secret_that_fails_leaves_out_only_its_variable() {
    let broker = ScriptedBroker::new("works");
    let mut expired = static_token("jira");
    expired.expires_at_ms = Some(2);
    let mut revoked = static_token("old");
    revoked.status = CredentialStatus::Revoked;
    let mut empty = static_token("tracker");
    empty.access_token_secret = None;
    let resolver = brokered(
        broker.clone(),
        [static_token("git"), expired, revoked, empty],
        vec![
            plain("AWS_REGION", "eu-west-1"),
            secret("GH_TOKEN", "git"),
            secret("GONE", "deleted"),
            secret("JIRA_TOKEN", "jira"),
            secret("OLD_TOKEN", "old"),
            secret("TRACKER", "tracker"),
        ],
    )
    .await;

    let resolved = resolve(&resolver, LINUX).await;

    assert_eq!(resolved.env["AWS_REGION"], "eu-west-1");
    assert_eq!(resolved.secret_env.keys().collect::<Vec<_>>(), ["GH_TOKEN"]);
    assert_eq!(
        missing(&resolved),
        [
            ("GONE", "credential deleted no longer exists"),
            ("JIRA_TOKEN", "credential jira has expired"),
            ("OLD_TOKEN", "credential old was revoked"),
            ("TRACKER", "credential tracker has no value yet"),
        ]
    );
    assert_eq!(broker.calls(), 1, "the records alone rule the others out");
    assert_eq!(
        missing_suffix(&resolved.missing[1..2]),
        " (started without JIRA_TOKEN: credential jira has expired)"
    );
    assert_eq!(missing_suffix(&[]), "");
}

#[tokio::test(flavor = "current_thread")]
async fn secrets_that_have_to_stay_in_the_runtime_never_leave_it() {
    let broker = ScriptedBroker::new("brokered-secret");
    let vaults = Arc::new(MemoryVaults::new());
    let own = vaults.memory_with_broker(UNIVERSE, broker.clone());
    let mut credential = static_token("jira");
    credential.exposure = CredentialExposure::Brokered;
    add_credentials(&own, [credential]).await;
    declare_provider(
        &own,
        "github",
        CredentialProviderConfig::GitHubApp(credentials::GitHubAppConfig {
            app_id: "12345".to_owned(),
            api_base_url: DEFAULT_GITHUB_API_BASE_URL.to_owned(),
        }),
        Some("app-private-key"),
        None,
    )
    .await;
    declare_provider(
        &vaults.shared(SHARED, "team"),
        MODEL_PROVIDER,
        model_config(),
        Some("kept-key"),
        Some(false),
    )
    .await;
    let resolver = resolver(
        vaults,
        vec![
            provider_key("APP_KEY", "github", UNIVERSE),
            secret("JIRA_TOKEN", "jira"),
            provider_key("OPENAI_API_KEY", MODEL_PROVIDER, SHARED),
        ],
    );

    let resolved = resolve(&resolver, LINUX).await;

    assert!(resolved.secret_env.is_empty());
    let reasons = missing(&resolved);
    assert_eq!(
        reasons.iter().map(|(name, _)| *name).collect::<Vec<_>>(),
        ["APP_KEY", "JIRA_TOKEN", "OPENAI_API_KEY"]
    );
    assert!(reasons[0].1.contains("GitHub App"), "{}", reasons[0].1);
    assert!(reasons[1].1.contains("brokered"), "{}", reasons[1].1);
    assert!(
        reasons[2].1.contains("does not allow its API key"),
        "{}",
        reasons[2].1
    );
    assert!(!format!("{resolved:?}").contains("app-private-key"));
    assert_eq!(broker.calls(), 0);
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn a_service_that_does_not_answer_is_asked_again() {
    let away = || CredentialBrokerError::RefreshFailed {
        credential_id: CredentialId::new("jira"),
        message: "connection refused, token=quoted-secret".to_owned(),
        temporary: true,
    };
    let variables = || vec![secret("JIRA_TOKEN", "jira")];
    let credentials = || [static_token("jira")];

    let broker = ScriptedBroker::slow("renewed", Duration::ZERO, [away(), away()]);
    let resolver = brokered(broker.clone(), credentials(), variables()).await;
    let started = Instant::now();
    let resolved = resolve(&resolver, LINUX).await;
    assert_eq!(resolved.secret_env["JIRA_TOKEN"].value.expose(), "renewed");
    assert_eq!(broker.calls(), 3);
    assert!(started.elapsed() < Duration::from_secs(5));

    let broker = ScriptedBroker::slow("never", Duration::ZERO, [away(), away(), away()]);
    let resolver = brokered(broker.clone(), credentials(), variables()).await;
    let resolved = resolve(&resolver, LINUX).await;
    assert_eq!(broker.calls(), 3, "not forever");
    assert_eq!(
        missing(&resolved),
        [(
            "JIRA_TOKEN",
            "credential jira could not be renewed: its sign-in service did not answer"
        )]
    );
    assert!(
        !format!("{resolved:?}").contains("quoted-secret"),
        "what a remote service answers is not repeated"
    );

    let refused = CredentialBrokerError::RefreshFailed {
        credential_id: CredentialId::new("jira"),
        message: "invalid_client".to_owned(),
        temporary: false,
    };
    let broker = ScriptedBroker::slow("never", Duration::ZERO, [refused]);
    let resolver = brokered(broker.clone(), credentials(), variables()).await;
    let started = Instant::now();
    let resolved = resolve(&resolver, LINUX).await;
    assert_eq!(broker.calls(), 1, "a refusal is final");
    assert_eq!(started.elapsed(), Duration::ZERO);
    assert_eq!(
        missing(&resolved),
        [("JIRA_TOKEN", "credential jira could not be renewed")]
    );

    // The broker can learn the state of a credential only by using it.
    let dead = CredentialBrokerError::CredentialNotActive {
        credential_id: CredentialId::new("jira"),
        status: CredentialStatus::NeedsReauth,
    };
    let broker = ScriptedBroker::slow("never", Duration::ZERO, [dead]);
    let resolver = brokered(broker, credentials(), variables()).await;
    assert_eq!(
        missing(&resolve(&resolver, LINUX).await),
        [(
            "JIRA_TOKEN",
            "credential jira needs someone to sign in again"
        )]
    );
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn a_command_does_not_wait_for_a_renewal_that_hangs_and_does_not_cut_it_off() {
    let broker = ScriptedBroker::slow("late", Duration::from_secs(30), []);
    let resolver = brokered(
        broker.clone(),
        [static_token("jira")],
        vec![
            plain("AWS_REGION", "eu-west-1"),
            secret("JIRA_TOKEN", "jira"),
        ],
    )
    .await;
    let started = Instant::now();

    let resolved = resolve(&resolver, LINUX).await;

    assert_eq!(started.elapsed(), SOURCE_DEADLINE);
    assert_eq!(resolved.env.len(), 1);
    assert_eq!(
        missing(&resolved),
        [("JIRA_TOKEN", "credential jira could not be read in time")]
    );
    // A renewal has to store the token it was given.
    assert_eq!(broker.running.load(Ordering::SeqCst), 1);

    // The next command waits for the same one, but not longer either.
    let started = Instant::now();
    let resolved = resolve(&resolver, LINUX).await;
    assert_eq!(started.elapsed(), SOURCE_DEADLINE);
    assert_eq!(resolved.missing.len(), 1);
    assert_eq!(broker.calls(), 1, "renewals do not pile up");

    tokio::time::sleep(Duration::from_secs(11)).await;
    assert_eq!(broker.running.load(Ordering::SeqCst), 0);
    resolve(&resolver, LINUX).await;
    assert_eq!(broker.calls(), 2, "then it is asked again");
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn each_secret_is_read_once_and_only_a_few_at_a_time() {
    let broker = ScriptedBroker::slow("token", Duration::from_millis(100), []);
    let names: Vec<_> = (0..20).map(|index| format!("cred-{index:02}")).collect();
    // Every credential supplies two variables, one of them a file.
    let variables = names
        .iter()
        .enumerate()
        .flat_map(|(index, id)| {
            [
                secret(&format!("A_{index:02}"), id),
                as_file(secret(&format!("B_{index:02}"), id)),
            ]
        })
        .collect();
    let resolver = brokered(
        broker.clone(),
        names.iter().map(|id| static_token(id)),
        variables,
    )
    .await;
    let started = Instant::now();

    let own = BTreeMap::from([("A_00".to_owned(), "own".to_owned())]);
    let resolved = resolver.resolve(&environment(), LINUX, &own).await.unwrap();

    assert_eq!(resolved.secret_env.len(), 39);
    assert_eq!(broker.calls(), 20);
    assert_eq!(
        broker.most_running.load(Ordering::SeqCst),
        CONCURRENT_SOURCES
    );
    assert!(started.elapsed() < Duration::from_millis(500));
}

#[tokio::test(flavor = "current_thread")]
async fn a_secret_comes_from_the_vault_its_variable_names() {
    let vaults = Arc::new(MemoryVaults::new());
    let own = ScriptedBroker::new("own-token");
    let shared = ScriptedBroker::new("shared-token");
    for (vault_id, broker) in [(UNIVERSE, &own), (SHARED, &shared)] {
        add_credentials(
            &vaults.memory_with_broker(vault_id, broker.clone()),
            [static_token("cred_repo")],
        )
        .await;
    }
    vaults.attach(UNIVERSE, &[SHARED]);
    let resolver = resolver(
        vaults,
        vec![
            secret_in("AGAIN_TOKEN", "cred_repo", SHARED),
            secret_in("OWN_TOKEN", "cred_repo", UNIVERSE),
            secret_in("SHARED_TOKEN", "cred_repo", SHARED),
        ],
    );

    let resolved = resolve(&resolver, LINUX).await;

    for (name, token) in [
        ("AGAIN_TOKEN", "shared-token"),
        ("OWN_TOKEN", "own-token"),
        ("SHARED_TOKEN", "shared-token"),
    ] {
        assert_eq!(resolved.secret_env[name].value.expose(), token);
    }
    assert_eq!((own.calls(), shared.calls()), (1, 1));
}

#[tokio::test(flavor = "current_thread")]
async fn files_need_a_daemon_that_writes_them() {
    let broker = ScriptedBroker::new("secret");
    let mut expired = static_token("old");
    expired.expires_at_ms = Some(2);
    let resolver = brokered(
        broker.clone(),
        [static_token("deploy"), expired],
        vec![
            as_file(secret("OLD_KEY", "old")),
            as_file(plain("OWN_CONFIG", "ours")),
            as_file(secret("SSH_KEY", "deploy")),
            as_file(plain("TNS_CONFIG", "listener")),
            plain("AWS_REGION", "eu-west-1"),
        ],
    )
    .await;
    let own = BTreeMap::from([("OWN_CONFIG".to_owned(), "/etc/own".to_owned())]);

    let resolved = resolver.resolve(&environment(), LINUX, &own).await.unwrap();
    assert_eq!(resolved.env.keys().collect::<Vec<_>>(), ["AWS_REGION"]);
    for (name, content, delivery) in [
        ("SSH_KEY", "secret", SecretDelivery::File),
        ("TNS_CONFIG", "listener", SecretDelivery::PlainFile),
    ] {
        let variable = &resolved.secret_env[name];
        assert_eq!(variable.delivery, delivery);
        assert_eq!(variable.value.expose(), content);
    }
    assert_eq!(resolved.secret_env.len(), 2);
    assert_eq!(
        missing(&resolved),
        [("OLD_KEY", "credential old has expired")]
    );
    // The files of the variables that are left out stay on the machine.
    assert_eq!(
        resolved.secret_files.as_deref().unwrap(),
        ["OLD_KEY", "OWN_CONFIG", "SSH_KEY", "TNS_CONFIG"]
    );

    let calls = broker.calls();
    let older = resolve(&resolver, WITHOUT_FILES).await;
    assert_eq!(older.env.keys().collect::<Vec<_>>(), ["AWS_REGION"]);
    assert!(older.secret_env.is_empty());
    assert_eq!(older.secret_files, None, "it would not know the field");
    assert_eq!(older.missing.len(), 4);
    assert!(
        older
            .missing
            .iter()
            .all(|variable| variable.reason.contains("secrets.file"))
    );
    assert_eq!(broker.calls(), calls, "nothing to read");
}

#[tokio::test(flavor = "current_thread")]
async fn a_value_that_would_stop_the_command_is_left_out() {
    let large = "x".repeat(LONGEST_VARIABLE_BYTES);
    let resolver = brokered(
        ScriptedBroker::new(&large),
        [static_token("large")],
        vec![
            as_file(secret("LARGE_FILE", "large")),
            secret("LARGE_VALUE", "large"),
        ],
    )
    .await;
    let resolved = resolve(&resolver, LINUX).await;
    assert!(resolved.secret_env.contains_key("LARGE_FILE"));
    assert_eq!(
        missing(&resolved),
        [(
            "LARGE_VALUE",
            "credential large is too large for a variable; deliver it as a file"
        )]
    );

    let resolver = brokered(
        ScriptedBroker::new("a\0b"),
        [static_token("binary")],
        vec![secret("BINARY", "binary")],
    )
    .await;
    let resolved = resolve(&resolver, LINUX).await;
    assert!(resolved.secret_env.is_empty());
    assert!(missing(&resolved)[0].1.contains("NUL"));
}

#[test]
fn a_daemon_says_what_it_can_do_with_variables() {
    let handshake = |os, secrets| {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../environments/environment-protocol/fixtures/data/initialize.json"
        ))
        .expect("the fixture");
        let mut handshake: InitializeResponse =
            serde_json::from_value(fixture["response"].clone()).expect("a handshake");
        handshake.platform = PlatformFacts::without_shells(os);
        handshake.capabilities = DataCapabilities {
            secrets,
            ..DataCapabilities::default()
        };
        VariableTarget::from(&handshake)
    };
    let files = Some(SecretCapabilities {
        file: true,
        hidden: false,
    });
    assert_eq!(handshake(OperatingSystem::Linux, files.clone()), LINUX);
    assert_eq!(handshake(OperatingSystem::Windows, files), WINDOWS);
    assert_eq!(handshake(OperatingSystem::Linux, None), WITHOUT_FILES);
    assert_eq!(
        handshake(OperatingSystem::Macos, Some(SecretCapabilities::default())),
        WITHOUT_FILES
    );
}

#[test]
fn a_credential_without_an_audience_is_asked_for_the_environment() {
    let mut credential = CredentialRecord {
        credential_id: CredentialId::new("cred_1"),
        provider_id: "static".to_owned(),
        provider_kind: CredentialProviderKind::StaticToken,
        exposure: CredentialExposure::Retrievable,
        created_by: api::Attribution::Local,
        display_name: None,
        subject_hint: None,
        scopes: Vec::new(),
        audience: None,
        access_token_secret: None,
        refresh_token_secret: None,
        oauth_client: None,
        expires_at_ms: None,
        status: CredentialStatus::Active,
        metadata: serde_json::Value::Object(Default::default()),
        last_leased_at_ms: None,
        lease_count: 0,
        created_at_ms: 1,
        updated_at_ms: 1,
    };
    assert_eq!(
        token_audience_for_credential(&credential, &environment()),
        TokenAudience::McpResource("environment:environment_1".to_owned())
    );
    credential.audience = Some("https://jira.example.com".to_owned());
    assert_eq!(
        token_audience_for_credential(&credential, &environment()),
        TokenAudience::McpResource("https://jira.example.com".to_owned())
    );
}

#[derive(Default)]
struct RecordingExecutor {
    processes: Mutex<Vec<ProcessRequest>>,
}

fn running() -> ProcessOutput {
    ProcessOutput {
        status: ProcessStatus::Running,
        handle: Some(ProcessHandle::new("proc-1")),
        pid: Some(1),
        exit_code: None,
        failure: None,
        stdout: StreamOutput::default(),
        stderr: StreamOutput::default(),
        omitted_bytes: 0,
        leftover_processes: Vec::new(),
        missing_variables: Vec::new(),
        workspace_notices: Vec::new(),
    }
}

#[async_trait]
impl ProcessExecutor for RecordingExecutor {
    async fn run_process(&self, request: ProcessRequest) -> ProcessExecResult<ProcessOutput> {
        self.processes.lock().unwrap().push(request);
        Ok(running())
    }

    async fn continue_process(
        &self,
        _request: ContinueProcessRequest,
    ) -> ProcessExecResult<ProcessOutput> {
        Ok(running())
    }
}

fn wrapped(
    resolver: &EnvironmentVariableResolver,
    inner: &Arc<RecordingExecutor>,
) -> EnvironmentToolContext {
    let context = EnvironmentToolContext::new(
        Some(inner.clone()),
        Arc::new(harness::storage::InMemoryBlobStore::new()),
    );
    resolver.wrap_context(context, environment(), LINUX)
}

#[tokio::test(flavor = "current_thread")]
async fn a_process_says_once_what_it_was_started_without() {
    let mut expired = static_token("jira");
    expired.expires_at_ms = Some(2);
    let resolver = brokered(
        ScriptedBroker::new("git-secret"),
        [static_token("git"), expired],
        vec![
            plain("AWS_REGION", "eu-west-1"),
            secret("GH_TOKEN", "git"),
            secret("JIRA_TOKEN", "jira"),
        ],
    )
    .await;
    let inner = Arc::new(RecordingExecutor::default());
    let process = wrapped(&resolver, &inner).process.unwrap();
    let mut request = ProcessRequest::argv(["git", "push"]);
    request.env = BTreeMap::from([("CI".to_owned(), "1".to_owned())]);

    // The tool returns while the command still runs.
    let started = process.run_process(request).await.unwrap();
    assert_eq!(started.status, ProcessStatus::Running);
    assert_eq!(
        started.missing_variables,
        [MissingVariable::new(
            "JIRA_TOKEN",
            "credential jira has expired"
        )]
    );
    let sent = inner.processes.lock().unwrap().remove(0);
    assert_eq!(
        sent.env,
        BTreeMap::from([
            ("AWS_REGION".to_owned(), "eu-west-1".to_owned()),
            ("CI".to_owned(), "1".to_owned()),
        ])
    );
    assert_eq!(sent.secret_env["GH_TOKEN"].value.expose(), "git-secret");
    assert_eq!(sent.secret_files, Some(Vec::new()));
    assert!(!format!("{sent:?}").contains("git-secret"));

    let read = process
        .continue_process(ContinueProcessRequest::wait(
            ProcessHandle::new("proc-1"),
            Some(1),
        ))
        .await
        .unwrap();
    assert!(read.missing_variables.is_empty());
}

/// What starts without the tools, such as a job of the API, takes the variables into
/// its command itself.
#[tokio::test(flavor = "current_thread")]
async fn a_command_that_is_started_directly_gets_the_variables_it_does_not_set() {
    let mut expired = static_token("jira");
    expired.expires_at_ms = Some(2);
    let resolver = brokered(
        ScriptedBroker::new("git-secret"),
        [static_token("git"), expired],
        vec![secret("GH_TOKEN", "git"), secret("JIRA_TOKEN", "jira")],
    )
    .await;
    for (own, left_out) in [
        (BTreeMap::new(), vec!["JIRA_TOKEN"]),
        (
            BTreeMap::from([("JIRA_TOKEN".to_owned(), "own".to_owned())]),
            vec![],
        ),
    ] {
        let mut command = ProcessRequest {
            env: own.clone(),
            ..ProcessRequest::argv(["true"])
        };
        let missing = resolver
            .resolve(&environment(), LINUX, &command.env)
            .await
            .unwrap()
            .add_to_process(&mut command);
        assert_eq!(
            missing
                .iter()
                .map(|variable| variable.name.as_str())
                .collect::<Vec<_>>(),
            left_out
        );
        assert_eq!(command.env, own);
        assert_eq!(command.secret_env["GH_TOKEN"].value.expose(), "git-secret");
        assert!(!command.secret_env.contains_key("JIRA_TOKEN"));
    }
}

#[tokio::test(flavor = "current_thread")]
async fn nothing_starts_when_the_variables_cannot_be_listed() {
    let inner = Arc::new(RecordingExecutor::default());
    let process = wrapped(&unreadable_resolver(), &inner).process.unwrap();

    let error = process
        .run_process(ProcessRequest::argv(["true"]))
        .await
        .unwrap_err();

    assert!(matches!(error, ProcessError::Failed { ref message }
        if message.contains("the variables of environment environment_1 could not be read")));
    assert!(inner.processes.lock().unwrap().is_empty());
}
