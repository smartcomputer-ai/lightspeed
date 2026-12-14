use anyhow::Result;
use clap::{Args, Subcommand};

use crate::api_client::HttpAgentApi;

#[derive(Args, Debug, Clone)]
pub(crate) struct EnvArgs {
    #[command(subcommand)]
    command: EnvCommand,
}

#[derive(Subcommand, Debug, Clone)]
enum EnvCommand {
    /// See the providers this universe may use, or administer the
    /// deployment's provider controllers (deployment key).
    #[command(visible_alias = "providers")]
    Provider(ProviderArgs),
    /// Provision an environment from a provider template.
    Create(CreateArgs),
    /// Register an existing, Lightspeed-reachable envd WebSocket endpoint.
    Register(RegisterArgs),
    /// Declare an environment with a chosen id under a persistent
    /// registration key, before its machine exists. It waits for its
    /// machine: the first daemon the key admits under the registration name
    /// is bound to it. Declaring it again changes nothing.
    Declare(DeclareArgs),
    /// Forget the daemon bound to a declared environment and end its
    /// connection, so that a machine with a new identity can bind. The
    /// environment keeps its id and everything that references it.
    Release(EnvironmentResourceArgs),
    /// Bind the current universe to a provider that is not available to
    /// every universe, or unbind it (deployment key).
    #[command(visible_alias = "bindings")]
    Binding(BindingArgs),
    /// Browse templates offered by the providers available to the universe.
    #[command(visible_alias = "templates")]
    Template(TemplateArgs),
    /// Enable or disable provider-managed HTTPS ingress.
    Ingress(IngressArgs),
    /// List universe environments, optionally filtered by metadata.
    List(EnvListArgs),
    /// Read one universe environment.
    Read(EnvironmentResourceArgs),
    /// List the agents this environment advertises for external sessions.
    Agents(EnvironmentResourceArgs),
    /// Replace the display name and metadata of one universe environment.
    Update(EnvUpdateArgs),
    /// Close one universe environment.
    Close(EnvironmentResourceArgs),
    /// Move a provisioned environment to a power state (running, paused,
    /// suspended, stopped) through its provider; the provider owns every
    /// later transition, and a powered-down environment wakes when used.
    Power(PowerArgs),
    /// Bind, list, or unbind universe environment credentials.
    #[command(name = "credential", visible_alias = "credentials")]
    Credentials(CredentialArgs),
    /// Mint, list, read, update, rotate, or revoke registration keys that let
    /// outbound `lightspeed-envd` daemons register as environments.
    #[command(name = "registration-key", visible_alias = "registration-keys")]
    RegistrationKeys(RegistrationKeyArgs),
}

#[derive(Args, Debug, Clone)]
struct RegistrationKeyArgs {
    #[command(subcommand)]
    command: RegistrationKeyCommand,
}

#[derive(Subcommand, Debug, Clone)]
enum RegistrationKeyCommand {
    /// Mint a key. The secret is printed exactly once.
    Create(RegistrationKeyCreateArgs),
    /// Declare a key with a secret you supply: afterwards the key of this id
    /// exists with this policy and answers to exactly that secret. Repeating
    /// the command changes nothing; a different secret retires the previous
    /// one at once. Generate one with `lightspeed environment
    /// registration-key generate-secret`.
    Put(RegistrationKeyPutArgs),
    /// Print a new secret for a key you will declare with `put`. Nothing is
    /// sent to a runtime and nothing is saved: keep the output in your
    /// secret store.
    GenerateSecret,
    /// List this universe's registration keys with their environment counts.
    List(ResourceArgs),
    /// Read one registration key.
    Read(RegistrationKeyResourceArgs),
    /// Replace a key's editable policy; unset flags clear their setting.
    Update(RegistrationKeyUpdateArgs),
    /// Retire the key's live secret and mint a new one, printed exactly
    /// once. Daemons it already admitted keep reconnecting.
    Rotate(RegistrationKeyResourceArgs),
    /// Stop a key from admitting new daemons; optionally close its
    /// environments.
    Revoke(RegistrationKeyRevokeArgs),
}

#[derive(Args, Debug, Clone)]
struct RegistrationKeyCreateArgs {
    #[arg(long)]
    json: bool,
    /// persistent: environments wait for their daemon to reconnect;
    /// ephemeral: they close once their daemon has been away longer than the
    /// grace. Immutable once the key exists.
    #[arg(long, value_enum, default_value_t = IdentityModeArg::Persistent)]
    mode: IdentityModeArg,
    /// The key's id within the universe; allocated when omitted.
    #[arg(long = "id")]
    registration_key_id: Option<String>,
    #[command(flatten)]
    policy: RegistrationKeyPolicyArgs,
}

#[derive(Args, Debug, Clone)]
struct RegistrationKeyPutArgs {
    #[arg(long)]
    json: bool,
    registration_key_id: String,
    /// persistent or ephemeral; it cannot be changed once the key exists.
    #[arg(long, value_enum, default_value_t = IdentityModeArg::Persistent)]
    mode: IdentityModeArg,
    #[command(flatten)]
    policy: RegistrationKeyPolicyArgs,
    #[command(flatten)]
    secret: crate::key_secrets::SecretSourceArgs,
}

impl IdentityModeArg {
    fn view(self) -> api::EnvironmentIdentityModeView {
        match self {
            Self::Persistent => api::EnvironmentIdentityModeView::Persistent,
            Self::Ephemeral => api::EnvironmentIdentityModeView::Ephemeral,
        }
    }
}

#[derive(Args, Debug, Clone)]
struct RegistrationKeyPolicyArgs {
    /// Group name shown for every environment this key admits.
    #[arg(long = "display-name")]
    display_name: String,
    /// Non-closed environments the key may have at once.
    #[arg(long = "max-active")]
    max_active: Option<u32>,
    /// Ephemeral keys: how long a disconnected daemon is waited for before
    /// its environment closes, such as 90s or 5m (default: 5m).
    #[arg(long, value_name = "DURATION", value_parser = crate::session_cli::parse_duration_ms)]
    grace: Option<u64>,
    /// Persistent keys only: close an environment whose daemon has been
    /// away longer than this, such as 12h or 30d.
    #[arg(long = "offline-close-after", value_name = "DURATION", value_parser = crate::session_cli::parse_duration_ms)]
    offline_close_after: Option<u64>,
    /// Persistent keys only: admit only daemons whose registration name
    /// matches an environment declared under this key
    /// (`environment declare`).
    #[arg(long = "declared-only")]
    declared_only: bool,
    /// Stop admitting new daemons after this long, such as 24h or 7d.
    #[arg(long = "expires-in", value_name = "DURATION", value_parser = crate::session_cli::parse_duration_ms)]
    expires_in: Option<u64>,
}

impl RegistrationKeyPolicyArgs {
    fn expires_at_ms(&self) -> Result<Option<i64>> {
        let Some(expires_in_ms) = self.expires_in else {
            return Ok(None);
        };
        let now_ms = i64::try_from(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_millis(),
        )?;
        Ok(Some(now_ms.saturating_add(
            i64::try_from(expires_in_ms).unwrap_or(i64::MAX),
        )))
    }
}

#[derive(Args, Debug, Clone)]
struct RegistrationKeyUpdateArgs {
    #[arg(long)]
    json: bool,
    registration_key_id: String,
    #[command(flatten)]
    policy: RegistrationKeyPolicyArgs,
}

#[derive(clap::ValueEnum, Debug, Clone, Copy)]
enum IdentityModeArg {
    Persistent,
    Ephemeral,
}

#[derive(Args, Debug, Clone)]
struct RegistrationKeyResourceArgs {
    #[arg(long)]
    json: bool,
    registration_key_id: String,
}

#[derive(Args, Debug, Clone)]
struct RegistrationKeyRevokeArgs {
    #[command(flatten)]
    common: RegistrationKeyResourceArgs,
    /// Also close every non-closed environment the key admitted.
    #[arg(long = "close-environments")]
    close_environments: bool,
}

#[derive(Args, Debug, Clone)]
struct PowerArgs {
    #[command(flatten)]
    common: EnvironmentResourceArgs,
    /// One of: running, paused, suspended, stopped.
    #[arg(value_enum)]
    power: PowerArg,
}

#[derive(clap::ValueEnum, Debug, Clone, Copy)]
enum PowerArg {
    Running,
    Paused,
    Suspended,
    Stopped,
}

impl From<PowerArg> for api::EnvironmentPowerStateView {
    fn from(value: PowerArg) -> Self {
        match value {
            PowerArg::Running => Self::Running,
            PowerArg::Paused => Self::Paused,
            PowerArg::Suspended => Self::Suspended,
            PowerArg::Stopped => Self::Stopped,
        }
    }
}

#[derive(Args, Debug, Clone)]
struct ResourceArgs {
    #[arg(long)]
    json: bool,
}

#[derive(Args, Debug, Clone)]
struct EnvListArgs {
    #[arg(long)]
    provider: Option<String>,
    #[arg(long)]
    registration_key: Option<String>,
    /// Also list closed environments.
    #[arg(long)]
    include_closed: bool,
    /// Most environments per page (1-500; default 100).
    #[arg(long)]
    limit: Option<u32>,
    /// Start after this environment id: a previous page's `nextAfter`.
    #[arg(long)]
    after: Option<String>,
    #[command(flatten)]
    common: ResourceArgs,
    #[command(flatten)]
    metadata: crate::session_cli::MetadataPairs,
}

#[derive(Args, Debug, Clone)]
struct EnvUpdateArgs {
    #[command(flatten)]
    common: EnvironmentResourceArgs,
    /// The new display name; omit to clear it.
    #[arg(long = "display-name")]
    display_name: Option<String>,
    /// The complete new metadata; omit every pair to clear it.
    #[command(flatten)]
    metadata: crate::session_cli::MetadataPairs,
}

#[derive(Args, Debug, Clone)]
struct EnvironmentResourceArgs {
    #[arg(long)]
    json: bool,
    environment_id: String,
}

#[derive(Args, Debug, Clone)]
struct CredentialArgs {
    #[command(subcommand)]
    command: CredentialCommand,
}

#[derive(Subcommand, Debug, Clone)]
enum CredentialCommand {
    /// Supply an environment variable of the environment from a retrievable
    /// credential or from a model provider's API key.
    Bind(CredentialBindArgs),
    /// List the environment variables bound for an environment.
    List(CredentialListArgs),
    /// Stop supplying an environment variable.
    Unbind(CredentialUnbindArgs),
}

#[derive(Args, Debug, Clone)]
struct CredentialListArgs {
    #[arg(long)]
    json: bool,
    environment_id: String,
}

#[derive(Args, Debug, Clone)]
struct CredentialBindArgs {
    #[command(flatten)]
    common: CredentialListArgs,
    #[arg(long = "env-name")]
    env_name: String,
    /// A credential created with retrievable exposure: commands on the
    /// machine receive its plain value.
    #[arg(long = "credential", conflicts_with = "provider_id")]
    credential_id: Option<String>,
    /// A model API key provider, whose stored key is supplied.
    #[arg(long = "provider-id", conflicts_with = "credential_id")]
    provider_id: Option<String>,
    /// The vault that holds the --credential or --provider-id source: a shared
    /// vault of the universe, by handle or UUID, or the universe's UUID for
    /// its own vault. Omitted, the source is looked up through the
    /// universe's vaults.
    #[arg(long, value_name = "VAULT")]
    vault: Option<String>,
}

#[derive(Args, Debug, Clone)]
struct CredentialUnbindArgs {
    #[command(flatten)]
    common: CredentialListArgs,
    #[arg(long = "env-name")]
    env_name: String,
}

impl EnvArgs {
    /// Whether the command runs without a runtime connection.
    pub(crate) fn offline(&self) -> bool {
        matches!(
            &self.command,
            EnvCommand::RegistrationKeys(RegistrationKeyArgs {
                command: RegistrationKeyCommand::GenerateSecret
            })
        )
    }
}

pub(crate) async fn handle(args: EnvArgs) -> Result<()> {
    match args.command {
        EnvCommand::Provider(args) => provider(args).await,
        EnvCommand::Create(args) => create(args).await,
        EnvCommand::Register(args) => register(args).await,
        EnvCommand::Declare(args) => declare(args).await,
        EnvCommand::Release(args) => release(args).await,
        EnvCommand::Binding(args) => binding(args).await,
        EnvCommand::Template(args) => template(args).await,
        EnvCommand::Ingress(args) => ingress(args).await,
        EnvCommand::List(args) => list(args).await,
        EnvCommand::Read(args) => read(args).await,
        EnvCommand::Agents(args) => agents(args).await,
        EnvCommand::Update(args) => update(args).await,
        EnvCommand::Close(args) => close(args).await,
        EnvCommand::Power(args) => power(args).await,
        EnvCommand::Credentials(args) => credentials(args).await,
        EnvCommand::RegistrationKeys(args) => registration_keys(args).await,
    }
}

async fn registration_keys(args: RegistrationKeyArgs) -> Result<()> {
    match args.command {
        RegistrationKeyCommand::GenerateSecret => crate::key_secrets::print_generated_secret(
            crate::key_secrets::SecretKind::RegistrationKey,
        ),
        RegistrationKeyCommand::Create(args) => {
            let expires_at_ms = args.policy.expires_at_ms()?;
            let response = HttpAgentApi::from_active()
                .create_environment_registration_key(api::EnvironmentRegistrationKeyCreateParams {
                    registration_key_id: args.registration_key_id,
                    display_name: args.policy.display_name,
                    identity_mode: args.mode.view(),
                    max_active_environments: args.policy.max_active,
                    ephemeral_disconnect_grace_ms: args.policy.grace,
                    offline_close_after_ms: args.policy.offline_close_after,
                    declared_only: args.policy.declared_only,
                    expires_at_ms,
                })
                .await
                .map_err(crate::api_client::api_error)?;
            print_json_or(args.json, &response, || {
                print_registration_secret(&response.registration_key, &response.secret.0)
            })
        }
        RegistrationKeyCommand::Put(args) => {
            let expires_at_ms = args.policy.expires_at_ms()?;
            let response = HttpAgentApi::from_active()
                .put_environment_registration_key(api::EnvironmentRegistrationKeyPutParams {
                    registration_key_id: args.registration_key_id,
                    display_name: args.policy.display_name,
                    identity_mode: args.mode.view(),
                    max_active_environments: args.policy.max_active,
                    ephemeral_disconnect_grace_ms: args.policy.grace,
                    offline_close_after_ms: args.policy.offline_close_after,
                    declared_only: args.policy.declared_only,
                    expires_at_ms,
                    secret: api::EnvironmentRegistrationSecretView(args.secret.read()?),
                })
                .await
                .map_err(crate::api_client::api_error)?;
            print_json_or(args.json, &response, || {
                print_registration_key(&response.registration_key);
                println!();
                println!(
                    "{}",
                    match (response.created, response.secret_replaced) {
                        (true, _) => "Created with the supplied secret.",
                        (false, true) =>
                            "Now answers to the supplied secret. The previous secret is retired.",
                        (false, false) => "Already as declared.",
                    }
                );
            })
        }
        RegistrationKeyCommand::Update(args) => {
            let expires_at_ms = args.policy.expires_at_ms()?;
            let response = HttpAgentApi::from_active()
                .update_environment_registration_key(api::EnvironmentRegistrationKeyUpdateParams {
                    registration_key_id: args.registration_key_id,
                    display_name: args.policy.display_name,
                    max_active_environments: args.policy.max_active,
                    ephemeral_disconnect_grace_ms: args.policy.grace,
                    offline_close_after_ms: args.policy.offline_close_after,
                    declared_only: args.policy.declared_only,
                    expires_at_ms,
                })
                .await
                .map_err(crate::api_client::api_error)?;
            print_json_or(args.json, &response, || {
                print_registration_key(&response.registration_key)
            })
        }
        RegistrationKeyCommand::Rotate(args) => {
            let response = HttpAgentApi::from_active()
                .rotate_environment_registration_key(api::EnvironmentRegistrationKeyRotateParams {
                    registration_key_id: args.registration_key_id,
                })
                .await
                .map_err(crate::api_client::api_error)?;
            print_json_or(args.json, &response, || {
                print_registration_secret(&response.registration_key, &response.secret.0)
            })
        }
        RegistrationKeyCommand::List(args) => {
            let response = HttpAgentApi::from_active()
                .list_environment_registration_keys(api::EnvironmentRegistrationKeyListParams {})
                .await
                .map_err(crate::api_client::api_error)?;
            print_json_or(args.json, &response, || {
                if response.registration_keys.is_empty() {
                    println!("No environment registration keys found.");
                }
                for key in &response.registration_keys {
                    print_registration_key(key);
                }
            })
        }
        RegistrationKeyCommand::Read(args) => {
            let response = HttpAgentApi::from_active()
                .read_environment_registration_key(api::EnvironmentRegistrationKeyReadParams {
                    registration_key_id: args.registration_key_id,
                })
                .await
                .map_err(crate::api_client::api_error)?;
            print_json_or(args.json, &response, || {
                print_registration_key(&response.registration_key)
            })
        }
        RegistrationKeyCommand::Revoke(args) => {
            let response = HttpAgentApi::from_active()
                .revoke_environment_registration_key(api::EnvironmentRegistrationKeyRevokeParams {
                    registration_key_id: args.common.registration_key_id,
                    close_environments: args.close_environments,
                })
                .await
                .map_err(crate::api_client::api_error)?;
            print_json_or(args.common.json, &response, || {
                print_registration_key(&response.registration_key);
                for environment_id in &response.closed_environment_ids {
                    println!("closing {environment_id}");
                }
            })
        }
    }
}

fn print_registration_key(key: &api::EnvironmentRegistrationKeyView) {
    crate::output::show(false, key).expect("serializable registration key metadata");
}

fn print_registration_secret(key: &api::EnvironmentRegistrationKeyView, secret: &str) {
    print_registration_key(key);
    println!();
    println!("Registration key (shown once, store it now):");
    println!("  {secret}");
    println!();
    println!("Bootstrap a daemon with:");
    println!("  LIGHTSPEED_ENVD_GATEWAY_URL=wss://<gateway>/environments/connect");
    println!("  LIGHTSPEED_ENVD_REGISTRATION_KEY_FILE=<file holding the key>");
    println!("  lightspeed-envd");
}

async fn power(args: PowerArgs) -> Result<()> {
    let response = HttpAgentApi::from_active()
        .put_environment_power(api::EnvironmentPowerPutParams {
            environment_id: args.common.environment_id,
            power: args.power.into(),
        })
        .await
        .map_err(crate::api_client::api_error)?;
    if args.common.json {
        crate::output::show(true, &response)
    } else {
        crate::output::show(
            false,
            &serde_json::json!({"environmentId":response.environment.environment_id,"status":response.environment.status}),
        )
    }
}

async fn update(args: EnvUpdateArgs) -> Result<()> {
    let response = HttpAgentApi::from_active()
        .update_environment(api::EnvironmentUpdateParams {
            environment_id: args.common.environment_id,
            display_name: args.display_name,
            metadata: args.metadata.map(),
        })
        .await
        .map_err(crate::api_client::api_error)?;
    crate::output::show(args.common.json, &response.environment)
}

async fn list(args: EnvListArgs) -> Result<()> {
    let response = HttpAgentApi::from_active()
        .list_environments(api::EnvironmentListParams {
            metadata: args.metadata.map(),
            provider_id: args.provider,
            registration_key_id: args.registration_key,
            include_closed: args.include_closed,
            limit: args.limit,
            after: args.after,
            ..Default::default()
        })
        .await
        .map_err(crate::api_client::api_error)?;
    if args.common.json {
        crate::output::show(true, &response)
    } else {
        crate::output::table(
            &response.environments,
            &[
                ("environmentId", "ID"),
                ("displayName", "NAME"),
                ("status", "STATUS"),
                ("state", "STATE"),
            ],
            "No environments found.",
        )?;
        if let Some(after) = &response.next_after {
            println!("More environments: pass --after {after}");
        }
        Ok(())
    }
}

async fn read(args: EnvironmentResourceArgs) -> Result<()> {
    let response = HttpAgentApi::from_active()
        .read_environment(api::EnvironmentReadParams {
            environment_id: args.environment_id,
        })
        .await?;
    crate::output::show(args.json, &response.environment)
}

async fn agents(args: EnvironmentResourceArgs) -> Result<()> {
    let response = HttpAgentApi::from_active()
        .list_environment_agents(api::EnvironmentAgentListParams {
            environment_id: args.environment_id,
        })
        .await
        .map_err(crate::api_client::api_error)?;
    if args.json {
        crate::output::show(true, &response)
    } else {
        crate::output::table(
            &response.agents,
            &[
                ("agentId", "ID"),
                ("displayName", "NAME"),
                ("driver", "DRIVER"),
            ],
            "This environment advertises no agents.",
        )
    }
}

async fn close(args: EnvironmentResourceArgs) -> Result<()> {
    let response = HttpAgentApi::from_active()
        .close_environment(api::EnvironmentCloseParams {
            environment_id: args.environment_id,
        })
        .await
        .map_err(crate::api_client::api_error)?;
    print_json_or(args.json, &response, || {
        if response.environment.state == api::EnvironmentStateView::Closed {
            println!("Closed {}.", response.environment.environment_id);
        } else {
            println!(
                "Closing {}; the provider removes its target. Use environment read to inspect completion.",
                response.environment.environment_id
            );
        }
    })
}

async fn credentials(args: CredentialArgs) -> Result<()> {
    match args.command {
        CredentialCommand::Bind(args) => {
            let vault = args.vault;
            let source = match (args.credential_id, args.provider_id) {
                (Some(credential_id), None) => api::EnvironmentCredentialSourceView::Credential {
                    credential_id,
                    vault,
                },
                (None, Some(provider_id)) => {
                    api::EnvironmentCredentialSourceView::ProviderKey { provider_id, vault }
                }
                _ => anyhow::bail!("specify exactly one of --credential and --provider-id"),
            };
            let response = HttpAgentApi::from_active()
                .bind_environment_credential(api::EnvironmentCredentialBindParams {
                    environment_id: args.common.environment_id,
                    env_name: args.env_name,
                    source,
                })
                .await
                .map_err(crate::api_client::api_error)?;
            print_json_or(args.common.json, &response, || {
                print_credential(&response.credential)
            })
        }
        CredentialCommand::List(args) => {
            let response = HttpAgentApi::from_active()
                .list_environment_credentials(api::EnvironmentCredentialListParams {
                    environment_id: args.environment_id,
                })
                .await
                .map_err(crate::api_client::api_error)?;
            print_json_or(args.json, &response, || {
                if response.credentials.is_empty() {
                    println!("No credentials bound to this environment.");
                }
                for credential in &response.credentials {
                    print_credential(credential);
                }
            })
        }
        CredentialCommand::Unbind(args) => {
            let response = HttpAgentApi::from_active()
                .unbind_environment_credential(api::EnvironmentCredentialUnbindParams {
                    environment_id: args.common.environment_id,
                    env_name: args.env_name,
                })
                .await
                .map_err(crate::api_client::api_error)?;
            print_json_or(args.common.json, &response, || {
                print_credential(&response.credential)
            })
        }
    }
}

fn print_credential(credential: &api::EnvironmentCredentialView) {
    crate::output::show(false, credential).expect("serializable credential binding");
}

pub(crate) fn print_json_or<T: serde::Serialize>(
    json: bool,
    value: &T,
    text: impl FnOnce(),
) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string_pretty(value)?);
    } else {
        text();
    }
    Ok(())
}

#[derive(Args, Debug, Clone)]
struct CreateArgs {
    #[command(flatten)]
    common: ResourceArgs,
    /// The environment's id; allocated when omitted.
    #[arg(long = "id")]
    environment_id: Option<String>,
    /// The provider to create the environment with; the universe needs an
    /// enabled binding to it.
    #[arg(long)]
    provider: String,
    #[arg(long)]
    template: String,
    /// Supply the same request ID when retrying an uncertain creation.
    #[arg(long)]
    request_id: String,
    #[arg(long)]
    display_name: Option<String>,
    #[command(flatten)]
    metadata: crate::session_cli::MetadataPairs,
}
#[derive(Args, Debug, Clone)]
struct RegisterArgs {
    #[command(flatten)]
    common: ResourceArgs,
    /// A ws://, wss:// or unix:// endpoint of envd reachable from the runtime.
    endpoint: String,
    /// The environment's id; allocated when omitted.
    #[arg(long = "id")]
    environment_id: Option<String>,
    /// Supply the same request ID when retrying registration.
    #[arg(long)]
    request_id: String,
    #[arg(long)]
    display_name: Option<String>,
    #[command(flatten)]
    metadata: crate::session_cli::MetadataPairs,
}
#[derive(Args, Debug, Clone)]
struct DeclareArgs {
    #[command(flatten)]
    common: EnvironmentResourceArgs,
    /// The persistent registration key whose daemons may fill the
    /// environment.
    #[arg(long = "key")]
    registration_key_id: String,
    /// The name the daemon registers under
    /// (`LIGHTSPEED_ENVD_REGISTRATION_NAME`), for example its pod name.
    #[arg(long = "registration-name")]
    registration_name: String,
    #[arg(long = "display-name")]
    display_name: Option<String>,
    #[command(flatten)]
    metadata: crate::session_cli::MetadataPairs,
}

#[derive(Args, Debug, Clone)]
struct BindingArgs {
    #[command(subcommand)]
    command: BindingCommand,
}
#[derive(Subcommand, Debug, Clone)]
enum BindingCommand {
    /// Let the selected universe use a provider that is not available to
    /// every universe (deployment key).
    Put {
        provider_id: String,
        #[arg(long)]
        json: bool,
    },
    /// Stop the selected universe from using a provider that is not
    /// available to every universe (deployment key).
    Delete {
        provider_id: String,
        #[arg(long)]
        json: bool,
    },
}
#[derive(Args, Debug, Clone)]
struct TemplateArgs {
    #[command(subcommand)]
    command: TemplateCommand,
}
#[derive(Subcommand, Debug, Clone)]
enum TemplateCommand {
    /// List the templates the providers available to the universe offer.
    List {
        /// Only this provider's templates; omit for every enabled binding.
        #[arg(long)]
        provider: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Read one template of a provider.
    Read {
        template_id: String,
        #[arg(long)]
        provider: String,
        #[arg(long)]
        json: bool,
    },
}
#[derive(Args, Debug, Clone)]
struct IngressArgs {
    /// Limit access to universe members (default) or allow public access.
    #[arg(long, value_enum, requires = "enable")]
    access: Option<IngressAccess>,
    #[command(flatten)]
    common: EnvironmentResourceArgs,
    #[arg(long, conflicts_with = "disable", required_unless_present = "disable")]
    enable: bool,
    #[arg(long)]
    disable: bool,
}
#[derive(clap::ValueEnum, Debug, Clone, Copy)]
enum IngressAccess {
    Universe,
    Public,
}

async fn create(args: CreateArgs) -> Result<()> {
    let response: api::EnvironmentCreateResponse = HttpAgentApi::from_active()
        .request(
            api::METHOD_ENVIRONMENTS_CREATE,
            api::EnvironmentCreateParams {
                request_id: args.request_id,
                environment_id: args.environment_id,
                provider_id: args.provider,
                template_id: args.template,
                display_name: args.display_name,
                metadata: args.metadata.map(),
                idle: None,
            },
        )
        .await?;
    if !args.common.json {
        println!("Provisioning requested; use environment read to inspect progress.");
    }
    crate::output::show(args.common.json, &response.environment)
}
async fn register(args: RegisterArgs) -> Result<()> {
    anyhow::ensure!(
        ["ws://", "wss://", "unix://"]
            .iter()
            .any(|scheme| args.endpoint.starts_with(scheme)),
        "envd endpoint must use ws://, wss:// or unix://"
    );
    let response: api::EnvironmentExternalCreateResponse = HttpAgentApi::from_active()
        .request(
            api::METHOD_ENVIRONMENTS_EXTERNAL_CREATE,
            api::EnvironmentExternalCreateParams {
                request_id: args.request_id,
                environment_id: args.environment_id,
                endpoint: args.endpoint,
                display_name: args.display_name,
                metadata: args.metadata.map(),
            },
        )
        .await?;
    crate::output::show(args.common.json, &response.environment)
}
async fn declare(args: DeclareArgs) -> Result<()> {
    let response: api::EnvironmentRegisteredPutResponse = HttpAgentApi::from_active()
        .request(
            api::METHOD_ENVIRONMENTS_REGISTERED_PUT,
            api::EnvironmentRegisteredPutParams {
                environment_id: args.common.environment_id,
                registration_key_id: args.registration_key_id,
                name: args.registration_name,
                display_name: args.display_name,
                metadata: args.metadata.map(),
            },
        )
        .await?;
    if args.common.json {
        return crate::output::show(true, &response);
    }
    crate::output::show(false, &response.environment)?;
    println!();
    println!(
        "{}",
        if response.created {
            "Declared. It is away until its daemon registers."
        } else {
            "Already declared."
        }
    );
    Ok(())
}
async fn release(args: EnvironmentResourceArgs) -> Result<()> {
    let response: api::EnvironmentRegisteredReleaseResponse = HttpAgentApi::from_active()
        .request(
            api::METHOD_ENVIRONMENTS_REGISTERED_RELEASE,
            api::EnvironmentRegisteredReleaseParams {
                environment_id: args.environment_id,
            },
        )
        .await?;
    if args.json {
        return crate::output::show(true, &response);
    }
    crate::output::show(false, &response.environment)?;
    println!();
    println!(
        "{}",
        if response.released {
            "Released. The next daemon its key admits under the registration name is bound to it."
        } else {
            "No daemon was bound."
        }
    );
    Ok(())
}
async fn binding(args: BindingArgs) -> Result<()> {
    let client = HttpAgentApi::from_active();
    match args.command {
        BindingCommand::Put { provider_id, json } => {
            let response: api::DeploymentProviderBindingPutResponse = client
                .request(
                    api::METHOD_DEPLOYMENT_PROVIDER_BINDINGS_PUT,
                    api::DeploymentProviderBindingPutParams {
                        universe: selected_universe("binding a provider")?,
                        provider_id,
                    },
                )
                .await?;
            crate::output::show(json, &response.binding)
        }
        BindingCommand::Delete { provider_id, json } => {
            let response: api::DeploymentProviderBindingDeleteResponse = client
                .request(
                    api::METHOD_DEPLOYMENT_PROVIDER_BINDINGS_DELETE,
                    api::DeploymentProviderBindingDeleteParams {
                        universe: selected_universe("deleting a binding")?,
                        provider_id,
                    },
                )
                .await?;
            if !json {
                println!("Deleted environment provider binding.");
            }
            crate::output::show(json, &response.binding)
        }
    }
}
async fn template(args: TemplateArgs) -> Result<()> {
    let client = HttpAgentApi::from_active();
    match args.command {
        TemplateCommand::List { provider, json } => {
            let response: api::EnvironmentTemplateListResponse = client
                .request(
                    api::METHOD_ENVIRONMENTS_TEMPLATES_LIST,
                    api::EnvironmentTemplateListParams {
                        provider_id: provider,
                    },
                )
                .await?;
            if json {
                crate::output::show(true, &response)
            } else {
                crate::output::table(
                    &response.templates,
                    &[
                        ("templateId", "ID"),
                        ("displayName", "NAME"),
                        ("providerId", "PROVIDER"),
                        ("powerStates", "POWER"),
                        ("deprecated", "DEPRECATED"),
                    ],
                    "No environment templates available.",
                )
            }
        }
        TemplateCommand::Read {
            template_id,
            provider,
            json,
        } => {
            let response: api::EnvironmentTemplateReadResponse = client
                .request(
                    api::METHOD_ENVIRONMENTS_TEMPLATES_READ,
                    api::EnvironmentTemplateReadParams {
                        provider_id: provider,
                        template_id,
                    },
                )
                .await?;
            crate::output::show(json, &response.template)
        }
    }
}
async fn ingress(args: IngressArgs) -> Result<()> {
    let response: api::EnvironmentIngressPutResponse = HttpAgentApi::from_active()
        .request(
            api::METHOD_ENVIRONMENTS_INGRESS_PUT,
            api::EnvironmentIngressPutParams {
                environment_id: args.common.environment_id,
                enabled: args.enable,
                access: args.access.map(|access| match access {
                    IngressAccess::Universe => api::EnvironmentIngressAccess::Universe,
                    IngressAccess::Public => api::EnvironmentIngressAccess::Public,
                }),
            },
        )
        .await?;
    crate::output::show(args.common.json, &response.environment)
}

#[derive(Args, Debug, Clone)]
struct ProviderPutArgs {
    provider_id: String,
    /// `ws://`, `wss://` or `unix://` URL of the provider controller.
    #[arg(long)]
    controller_endpoint: String,
    #[arg(long)]
    display_name: Option<String>,
    /// `ws://` or `wss://` base of the provider's data routes; omit to derive
    /// it from the controller endpoint. Required for a `unix://` controller.
    #[arg(long)]
    data_route_base: Option<String>,
    /// File holding the bearer credential the provider expects; omit every
    /// credential source to keep the stored one. A provider needs none.
    #[arg(long, group = "credential_source", conflicts_with = "clear_credential")]
    credential_file: Option<std::path::PathBuf>,
    /// Read the credential from this environment variable.
    #[arg(long, group = "credential_source", conflicts_with = "clear_credential")]
    credential_env: Option<String>,
    /// Read the credential from standard input.
    #[arg(long, group = "credential_source", conflicts_with = "clear_credential")]
    credential_stdin: bool,
    /// Remove the stored credential.
    #[arg(long)]
    clear_credential: bool,
    /// Limit use to universes bound to the provider (`environment binding put`).
    #[arg(long, group = "availability")]
    selected_universes: bool,
    /// Allow every universe. Omitting both availability flags keeps the current
    /// setting and defaults new providers to every universe.
    #[arg(long, group = "availability")]
    all_universes: bool,
    #[arg(long)]
    json: bool,
}

fn nonempty_secret(value: String) -> Result<String> {
    let value = value.trim().to_owned();
    anyhow::ensure!(!value.is_empty(), "the supplied credential is empty");
    Ok(value)
}

/// The universe a deployment-scoped binding command addresses, as the UUID
/// or handle the connection selects.
fn selected_universe(action: &str) -> Result<String> {
    crate::connection::ACTIVE
        .get()
        .and_then(|c| c.active_universe())
        .ok_or_else(|| anyhow::anyhow!("select a universe before {action}"))
}
#[derive(Args, Debug, Clone)]
struct ProviderArgs {
    #[command(subcommand)]
    command: ProviderCommand,
}
#[derive(Subcommand, Debug, Clone)]
enum ProviderCommand {
    /// The providers the selected universe may use: those available to
    /// every universe, and those it is bound to. With a provider ID, only
    /// that one.
    Available {
        provider_id: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// List the deployment's environment provider controllers (deployment key).
    List {
        #[arg(long)]
        json: bool,
    },
    /// Read one provider controller; its credential is never shown.
    Read {
        provider_id: String,
        #[arg(long)]
        json: bool,
    },
    /// Register or replace a provider controller.
    Put(ProviderPutArgs),
    /// Delete a provider controller that no universe is bound to and no open
    /// environment uses.
    Delete {
        provider_id: String,
        #[arg(long)]
        json: bool,
    },
}
async fn provider(args: ProviderArgs) -> Result<()> {
    let client = HttpAgentApi::from_active();
    match args.command {
        ProviderCommand::Available { provider_id, json } => match provider_id {
            None => {
                let response: api::AvailableEnvironmentProviderListResponse = client
                    .request(
                        api::METHOD_ENVIRONMENTS_PROVIDERS_LIST,
                        api::AvailableEnvironmentProviderListParams {},
                    )
                    .await?;
                if json {
                    crate::output::show(true, &response)
                } else {
                    crate::output::table(
                        &response.providers,
                        &[
                            ("providerId", "PROVIDER"),
                            ("availableToAllUniverses", "ALL UNIVERSES"),
                        ],
                        "No environment providers are available to this universe.",
                    )
                }
            }
            Some(provider_id) => {
                let response: api::AvailableEnvironmentProviderReadResponse = client
                    .request(
                        api::METHOD_ENVIRONMENTS_PROVIDERS_READ,
                        api::AvailableEnvironmentProviderReadParams { provider_id },
                    )
                    .await?;
                crate::output::show(json, &response.provider)
            }
        },
        ProviderCommand::List { json } => {
            let response: api::DeploymentEnvironmentProviderListResponse = client
                .request(
                    api::METHOD_DEPLOYMENT_ENVIRONMENT_PROVIDERS_LIST,
                    api::DeploymentEnvironmentProviderListParams {},
                )
                .await?;
            if json {
                crate::output::show(true, &response)
            } else {
                crate::output::table(
                    &response.providers,
                    &[
                        ("providerId", "ID"),
                        ("displayName", "NAME"),
                        ("controllerEndpoint", "CONTROLLER"),
                        ("hasCredential", "CREDENTIAL"),
                    ],
                    "No environment provider controllers configured.",
                )
            }
        }
        ProviderCommand::Read { provider_id, json } => {
            let response: api::DeploymentEnvironmentProviderReadResponse = client
                .request(
                    api::METHOD_DEPLOYMENT_ENVIRONMENT_PROVIDERS_READ,
                    api::DeploymentEnvironmentProviderReadParams { provider_id },
                )
                .await?;
            crate::output::show(json, &response.provider)
        }
        ProviderCommand::Put(args) => {
            let credential = if let Some(file) = args.credential_file.as_deref() {
                Some(crate::connection::read_secret(file)?)
            } else if let Some(variable) = &args.credential_env {
                Some(nonempty_secret(
                    std::env::var(variable)
                        .map_err(|_| anyhow::anyhow!("{variable} is not set"))?,
                )?)
            } else if args.credential_stdin {
                use std::io::Read as _;
                let mut input = String::new();
                std::io::stdin().read_to_string(&mut input)?;
                Some(nonempty_secret(input)?)
            } else {
                None
            };
            let response: api::DeploymentEnvironmentProviderPutResponse = client
                .request(
                    api::METHOD_DEPLOYMENT_ENVIRONMENT_PROVIDERS_PUT,
                    api::DeploymentEnvironmentProviderPutParams {
                        provider_id: args.provider_id,
                        display_name: args.display_name,
                        controller_endpoint: args.controller_endpoint,
                        data_route_base: args.data_route_base,
                        credential,
                        clear_credential: args.clear_credential,
                        available_to_all_universes: (args.all_universes || args.selected_universes)
                            .then_some(args.all_universes),
                    },
                )
                .await?;
            crate::output::show(args.json, &response.provider)
        }
        ProviderCommand::Delete { provider_id, json } => {
            let response: api::DeploymentEnvironmentProviderDeleteResponse = client
                .request(
                    api::METHOD_DEPLOYMENT_ENVIRONMENT_PROVIDERS_DELETE,
                    api::DeploymentEnvironmentProviderDeleteParams { provider_id },
                )
                .await?;
            if !json {
                println!("Deleted environment provider controller.");
            }
            crate::output::show(json, &response.provider)
        }
    }
}
