use std::io::Read as _;

use anyhow::{Context, Result};
use clap::{ArgGroup, Args, Subcommand, ValueEnum};

use crate::api_client::HttpAgentApi;
use crate::request_headers::request_headers_from_args;

#[derive(Args, Debug, Clone)]
pub(crate) struct CredentialArgs {
    /// Address a shared vault, by handle or UUID, instead of the selected
    /// universe's own vault. A shared vault holds credentials and GitHub
    /// Apps with their installation credentials. Through Platform this needs
    /// a Platform Admin.
    #[arg(long, global = true, value_name = "HANDLE")]
    vault: Option<String>,
    #[command(subcommand)]
    command: CredentialCommand,
}

#[derive(Subcommand, Debug, Clone)]
enum CredentialCommand {
    #[command(flatten)]
    Stored(StoredCredentialCommand),
    /// Not available: OAuth sign-in happens in the Platform.
    Login(CredentialLoginArgs),
    /// Manage GitHub App providers and installation credentials.
    Github(CredentialGithubArgs),
}

#[derive(Args, Debug, Clone)]
pub(crate) struct CredentialModelArgs {
    /// Address a shared vault, by handle or UUID, instead of the selected
    /// universe's own vault. A provider in a shared vault takes an API key
    /// or no authentication, never a sign-in (`--credential`). Through
    /// Platform this needs a Platform Admin.
    #[arg(long, global = true, value_name = "HANDLE")]
    vault: Option<String>,
    #[command(subcommand)]
    command: CredentialModelCommand,
}

#[derive(Subcommand, Debug, Clone)]
enum CredentialModelCommand {
    /// Read one stored model-provider connection without revealing its credential.
    Read(CredentialModelRemoveArgs),
    /// Declare a model provider: afterwards the provider of this id exists
    /// with this endpoint and this credential. The credential is an API key
    /// (stored encrypted), a credential obtained through sign-in (`--credential`,
    /// sent as a refreshed OAuth bearer token), or none (`--no-auth`).
    /// Without an API key source the stored key is kept, and a missing
    /// provider is created without one, to be set later.
    /// Repeating the command changes nothing.
    Put(Box<CredentialModelPutArgs>),
    /// List stored model provider credentials.
    List(CredentialModelListArgs),
    /// Remove a stored model provider credential.
    #[command(name = "delete")]
    Remove(CredentialModelRemoveArgs),
}

#[derive(Args, Clone)]
#[command(group(ArgGroup::new("api_key_source")))]
struct CredentialModelPutArgs {
    /// Emit the result as JSON.
    #[arg(long)]
    json: bool,
    /// model provider id from the session model selection (e.g. "openai",
    /// "anthropic"). Stored as the `model:<provider_id>` credential provider row.
    provider_id: String,
    /// Read the API key from this file.
    #[arg(long = "api-key-file", group = "api_key_source")]
    api_key_file: Option<std::path::PathBuf>,
    /// Read the API key from this environment variable.
    #[arg(long = "api-key-env", group = "api_key_source")]
    api_key_env: Option<String>,
    /// Read the API key from stdin.
    #[arg(long = "api-key-stdin", group = "api_key_source")]
    api_key_stdin: bool,
    /// A compatible provider's API base URL.
    #[arg(long)]
    base_url: Option<String>,
    /// Supported API kind; repeat for multiple kinds. Requires --base-url.
    #[arg(long = "api-kind", requires = "base_url")]
    api_kinds: Vec<String>,
    /// Extra request header with a plain, non-secret value, as NAME=VALUE.
    /// Repeat for several. Every reader of the provider sees the value.
    #[arg(long = "header", value_name = "NAME=VALUE", requires = "base_url")]
    headers: Vec<String>,
    /// Extra request header carrying a saved static-token credential's secret,
    /// sent raw, as NAME=CREDENTIAL_ID. Repeat for several. Names that carry a
    /// secret (`api-key`, `x-api-key`, `proxy-authorization`) are accepted
    /// only this way.
    #[arg(
        long = "header-credential",
        value_name = "NAME=CREDENTIAL_ID",
        requires = "base_url"
    )]
    header_credentials: Vec<String>,
    /// Register a credentialless endpoint.
    #[arg(long, group = "api_key_source", requires = "base_url")]
    no_auth: bool,
    /// Remove the stored API key; runs using the provider fail until one is
    /// set again.
    #[arg(long, group = "api_key_source")]
    clear_secret: bool,
    /// Use a stored OAuth credential, sent as a refreshed bearer token,
    /// instead of an API key.
    #[arg(long = "credential", group = "api_key_source")]
    credential_id: Option<String>,
    /// With --credential: the audience requested for its access token, typically
    /// the provider's API base URL. Omit only for an audience-unrestricted
    /// credential.
    #[arg(long, requires = "credential_id")]
    audience: Option<String>,
    /// Optional display name.
    #[arg(long = "display-name")]
    display_name: Option<String>,
    /// Let the stored API key be bound into environments of the universes
    /// that can use the provider. Without this flag or --no-bindable the
    /// current setting is kept, and a new provider takes its vault's
    /// default: allowed in a universe's own vault, refused in a shared one.
    #[arg(long, conflicts_with = "no_bindable")]
    bindable: bool,
    /// Refuse binding the stored API key into environments.
    #[arg(long = "no-bindable", conflicts_with = "bindable")]
    no_bindable: bool,
    /// Report what would change without changing it.
    #[arg(long = "dry-run")]
    dry_run: bool,
}

impl CredentialModelPutArgs {
    /// `None` keeps the stored setting, or takes the vault's default.
    fn bindable(&self) -> Option<bool> {
        match (self.bindable, self.no_bindable) {
            (true, _) => Some(true),
            (_, true) => Some(false),
            _ => None,
        }
    }
}

impl std::fmt::Debug for CredentialModelPutArgs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CredentialModelPutArgs")
            .field("provider_id", &self.provider_id)
            .field("api_key_file", &self.api_key_file)
            .field("api_key_env", &self.api_key_env)
            .field("api_key_stdin", &self.api_key_stdin)
            .field("clear_secret", &self.clear_secret)
            .finish_non_exhaustive()
    }
}

#[derive(Args, Debug, Clone)]
struct CredentialModelListArgs {
    /// Emit providers as JSON.
    #[arg(long)]
    json: bool,
    /// Also list the providers of the shared vaults the universe uses,
    /// after its own, with the vault of each.
    #[arg(long = "include-attached")]
    include_attached: bool,
}

#[derive(Args, Debug, Clone)]
struct CredentialModelRemoveArgs {
    /// Emit the removed provider as JSON.
    #[arg(long)]
    json: bool,
    /// model provider id (e.g. "openai") or full `model:<provider_id>` row id.
    provider_id: String,
}

#[derive(Args, Debug, Clone)]
struct CredentialGithubArgs {
    #[command(subcommand)]
    command: CredentialGithubCommand,
}

#[derive(Subcommand, Debug, Clone)]
enum CredentialGithubCommand {
    /// Manage GitHub App provider configurations.
    App(CredentialGithubAppArgs),
    /// Manage GitHub App installations and their credentials.
    Installation(CredentialGithubInstallationArgs),
}

#[derive(Args, Debug, Clone)]
struct CredentialGithubAppArgs {
    #[command(subcommand)]
    command: CredentialGithubAppCommand,
}

#[derive(Subcommand, Debug, Clone)]
enum CredentialGithubAppCommand {
    /// Register a GitHub App: stores the private key encrypted and the app
    /// config as a credential provider.
    #[command(name = "create")]
    Add(CredentialGithubAppAddArgs),
    /// List registered GitHub Apps.
    List(CredentialGithubAppListArgs),
    /// Read a registered GitHub App.
    Read(CredentialGithubAppReadArgs),
    /// Delete a registered GitHub App and its stored credential.
    #[command(name = "delete")]
    Remove(CredentialGithubAppRemoveArgs),
}

#[derive(Args, Clone)]
#[command(group(ArgGroup::new("private_key_source").required(true)))]
struct CredentialGithubAppAddArgs {
    /// Emit the created provider as JSON.
    #[arg(long)]
    json: bool,
    /// Optional stable provider id. Generated when omitted.
    #[arg(long = "id")]
    provider_id: Option<String>,
    /// GitHub's numeric app id (from the app settings page).
    #[arg(long = "app-id")]
    app_id: String,
    /// Read the private key PEM from this file.
    #[arg(long = "private-key-file", group = "private_key_source")]
    private_key_file: Option<std::path::PathBuf>,
    /// Read the private key PEM from this environment variable.
    #[arg(long = "private-key-env", group = "private_key_source")]
    private_key_env: Option<String>,
    /// Read the private key PEM from stdin.
    #[arg(long = "private-key-stdin", group = "private_key_source")]
    private_key_stdin: bool,
    /// REST API base URL; override for GitHub Enterprise Server.
    #[arg(long = "api-base-url")]
    api_base_url: Option<String>,
    /// Optional display name.
    #[arg(long = "display-name")]
    display_name: Option<String>,
}

impl std::fmt::Debug for CredentialGithubAppAddArgs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CredentialGithubAppAddArgs")
            .field("provider_id", &self.provider_id)
            .field("app_id", &self.app_id)
            .field("private_key_file", &self.private_key_file)
            .field("private_key_env", &self.private_key_env)
            .field("private_key_stdin", &self.private_key_stdin)
            .field("api_base_url", &self.api_base_url)
            .finish_non_exhaustive()
    }
}

#[derive(Args, Debug, Clone)]
struct CredentialGithubAppListArgs {
    /// Emit providers as JSON.
    #[arg(long)]
    json: bool,
}

#[derive(Args, Debug, Clone)]
struct CredentialGithubAppReadArgs {
    /// Emit the provider as JSON.
    #[arg(long)]
    json: bool,
    /// Provider id to read.
    provider_id: String,
}

#[derive(Args, Debug, Clone)]
struct CredentialGithubAppRemoveArgs {
    /// Emit the removed provider as JSON.
    #[arg(long)]
    json: bool,
    /// Provider id to remove.
    provider_id: String,
}

#[derive(Args, Debug, Clone)]
struct CredentialGithubInstallationArgs {
    #[command(subcommand)]
    command: CredentialGithubInstallationCommand,
}

#[derive(Subcommand, Debug, Clone)]
enum CredentialGithubInstallationCommand {
    /// List the app's installations, live from GitHub.
    List(CredentialGithubInstallationListArgs),
    /// Connect an installation as a credential; tokens are minted on demand.
    Connect(CredentialGithubInstallationConnectArgs),
}

#[derive(Args, Debug, Clone)]
struct CredentialGithubInstallationListArgs {
    /// Emit installations as JSON.
    #[arg(long)]
    json: bool,
    /// GitHub App provider id.
    #[arg(long = "app")]
    provider_id: String,
}

#[derive(Args, Debug, Clone)]
struct CredentialGithubInstallationConnectArgs {
    /// Emit the credential as JSON.
    #[arg(long)]
    json: bool,
    /// GitHub App provider id.
    #[arg(long = "app")]
    provider_id: String,
    /// GitHub user or organization the App is installed on. Without it or
    /// --installation-id, the App's only installation is connected.
    #[arg(long)]
    account: Option<String>,
    /// Installation id (from `installation list`).
    #[arg(long = "installation-id")]
    installation_id: Option<i64>,
    /// Optional stable credential id. Generated when omitted.
    #[arg(long = "credential-id")]
    credential_id: Option<String>,
    /// Optional display name.
    #[arg(long = "display-name")]
    display_name: Option<String>,
    /// Let the installation's short-lived tokens be bound into environments
    /// and leased to trusted services. Decided at creation.
    #[arg(long)]
    retrievable: bool,
}

#[derive(Args, Debug, Clone)]
struct StoredCredentialArgs {
    #[command(subcommand)]
    command: StoredCredentialCommand,
}

#[derive(Subcommand, Debug, Clone)]
enum StoredCredentialCommand {
    /// Declare a token credential: afterwards the credential of this id
    /// exists with these settings and holds exactly this secret. Repeating
    /// the command changes nothing; unset flags clear their setting.
    Put(CredentialPutArgs),
    /// Set or replace the secret of a token credential, keeping its settings,
    /// its id and every server, header or environment variable that
    /// references it.
    Replace(CredentialReplaceArgs),
    /// List stored external credentials.
    List(CredentialListArgs),
    /// Inspect external credential metadata without returning secret values.
    Read(CredentialReadArgs),
    /// Revoke an external credential.
    Revoke(CredentialRevokeArgs),
}

#[derive(Args, Clone)]
#[command(group(ArgGroup::new("secret_source").required(true)))]
struct CredentialPutArgs {
    /// Emit the result as JSON.
    #[arg(long)]
    json: bool,
    /// The credential's id.
    credential_id: String,
    /// Provider id recorded on the credential. Defaults to "static" and
    /// cannot be changed afterwards.
    #[arg(long = "provider-id")]
    provider_id: Option<String>,
    /// Read the secret from this file, such as a mounted secret file.
    #[arg(long = "secret-file", group = "secret_source")]
    secret_file: Option<std::path::PathBuf>,
    /// Read the secret from this environment variable.
    #[arg(long = "secret-env", group = "secret_source")]
    secret_env: Option<String>,
    /// Read the secret from stdin.
    #[arg(long = "secret-stdin", group = "secret_source")]
    secret_stdin: bool,
    #[arg(long = "display-name")]
    display_name: Option<String>,
    /// Subject hint (for example an account or user name).
    #[arg(long = "subject-hint")]
    subject_hint: Option<String>,
    /// Scope entry. Repeat to record multiple.
    #[arg(long = "scope")]
    scopes: Vec<String>,
    /// Audience the credential is bound to (for MCP: the server URL).
    #[arg(long)]
    audience: Option<String>,
    /// Expiry in unix milliseconds. Omit for a secret that does not expire.
    #[arg(long = "expires-at-ms")]
    expires_at_ms: Option<i64>,
    /// Let the plain secret be bound into environments and leased to trusted
    /// services. Without it the secret stays inside the runtime. Decided at
    /// creation and cannot be changed afterwards.
    #[arg(long)]
    retrievable: bool,
    /// Report what would change without changing it.
    #[arg(long = "dry-run")]
    dry_run: bool,
}

impl std::fmt::Debug for CredentialPutArgs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CredentialPutArgs")
            .field("credential_id", &self.credential_id)
            .field("secret_file", &self.secret_file)
            .field("secret_env", &self.secret_env)
            .field("secret_stdin", &self.secret_stdin)
            .field("audience", &self.audience)
            .finish_non_exhaustive()
    }
}

#[derive(Args, Clone)]
#[command(group(ArgGroup::new("secret_source").required(true)))]
struct CredentialReplaceArgs {
    /// Emit the updated credential as JSON.
    #[arg(long)]
    json: bool,
    /// Token credential whose secret to replace.
    credential_id: String,
    /// Read the new secret from this file, such as a mounted secret file.
    #[arg(long = "secret-file", group = "secret_source")]
    secret_file: Option<std::path::PathBuf>,
    /// Read the new secret from this environment variable.
    #[arg(long = "secret-env", group = "secret_source")]
    secret_env: Option<String>,
    /// Read the new secret from stdin.
    #[arg(long = "secret-stdin", group = "secret_source")]
    secret_stdin: bool,
    /// Expiry of the new secret in unix milliseconds. Omit for a secret that
    /// does not expire; the old secret's expiry is not carried over.
    #[arg(long = "expires-at-ms")]
    expires_at_ms: Option<i64>,
}

impl std::fmt::Debug for CredentialReplaceArgs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CredentialReplaceArgs")
            .field("credential_id", &self.credential_id)
            .field("secret_file", &self.secret_file)
            .field("secret_env", &self.secret_env)
            .field("secret_stdin", &self.secret_stdin)
            .finish_non_exhaustive()
    }
}

#[derive(Args, Debug, Clone)]
struct CredentialListArgs {
    /// Emit credentials as JSON.
    #[arg(long)]
    json: bool,
    /// Optional status filter.
    #[arg(long)]
    status: Option<CredentialStatusArg>,
    /// Also list the credentials of the shared vaults the universe uses,
    /// after its own, with the vault of each.
    #[arg(long = "include-attached")]
    include_attached: bool,
}

#[derive(Args, Debug, Clone)]
struct CredentialReadArgs {
    /// Emit the credential as JSON.
    #[arg(long)]
    json: bool,
    /// Credential id to read.
    credential_id: String,
}

#[derive(Args, Debug, Clone)]
struct CredentialRevokeArgs {
    /// Emit the revoked credential as JSON.
    #[arg(long)]
    json: bool,
    /// Credential id to revoke.
    credential_id: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum CredentialStatusArg {
    Active,
    NeedsReauth,
    Revoked,
    Failed,
}

impl From<CredentialStatusArg> for api::CredentialStatus {
    fn from(value: CredentialStatusArg) -> Self {
        match value {
            CredentialStatusArg::Active => Self::Active,
            CredentialStatusArg::NeedsReauth => Self::NeedsReauth,
            CredentialStatusArg::Revoked => Self::Revoked,
            CredentialStatusArg::Failed => Self::Failed,
        }
    }
}

/// Takes and ignores what the former sign-in command took, so every old
/// invocation reaches the pointer to the Platform instead of a parse error.
#[derive(Args, Debug, Clone)]
struct CredentialLoginArgs {
    #[arg(
        hide = true,
        num_args = 0..,
        trailing_var_arg = true,
        allow_hyphen_values = true
    )]
    ignored: Vec<String>,
}

/// Where `credential login` sends the user instead; the CLI has no sign-in
/// flow.
const CREDENTIAL_LOGIN_IN_PLATFORM: &str =
    "Sign-in happens in the Platform: open Credentials in the web app.";

impl CredentialArgs {
    /// Whether the command runs without a connection.
    pub(crate) fn offline(&self) -> bool {
        matches!(self.command, CredentialCommand::Login(_))
    }
}

pub(crate) async fn handle(args: CredentialArgs) -> Result<()> {
    let vault = args.vault.as_deref();
    match args.command {
        CredentialCommand::Stored(command) => stored(StoredCredentialArgs { command }, vault).await,
        CredentialCommand::Login(_) => anyhow::bail!(CREDENTIAL_LOGIN_IN_PLATFORM),
        CredentialCommand::Github(args) => github(args, vault).await,
    }
}

pub(crate) async fn model(args: CredentialModelArgs) -> Result<()> {
    let vault = args.vault.as_deref();
    match args.command {
        CredentialModelCommand::Read(args) => model_read(args, vault).await,
        CredentialModelCommand::Put(args) => model_put(*args, vault).await,
        CredentialModelCommand::List(args) => model_list(args, vault).await,
        CredentialModelCommand::Remove(args) => model_remove(args, vault).await,
    }
}

/// The client for a command: addressed at the shared vault `--vault` names,
/// or at the selected universe.
fn api_for(vault: Option<&str>) -> HttpAgentApi {
    HttpAgentApi::from_active().in_vault(vault.map(str::to_owned))
}

async fn github(args: CredentialGithubArgs, vault: Option<&str>) -> Result<()> {
    match args.command {
        CredentialGithubCommand::App(args) => match args.command {
            CredentialGithubAppCommand::Add(args) => github_app_add(args, vault).await,
            CredentialGithubAppCommand::List(args) => github_app_list(args, vault).await,
            CredentialGithubAppCommand::Read(args) => github_app_read(args, vault).await,
            CredentialGithubAppCommand::Remove(args) => github_app_remove(args, vault).await,
        },
        CredentialGithubCommand::Installation(args) => match args.command {
            CredentialGithubInstallationCommand::List(args) => {
                github_installation_list(args, vault).await
            }
            CredentialGithubInstallationCommand::Connect(args) => {
                github_installation_connect(args, vault).await
            }
        },
    }
}

async fn stored(args: StoredCredentialArgs, vault: Option<&str>) -> Result<()> {
    match args.command {
        StoredCredentialCommand::Put(args) => credential_put(args, vault).await,
        StoredCredentialCommand::Replace(args) => credential_replace(args, vault).await,
        StoredCredentialCommand::List(args) => credential_list(args, vault).await,
        StoredCredentialCommand::Read(args) => credential_read(args, vault).await,
        StoredCredentialCommand::Revoke(args) => credential_revoke(args, vault).await,
    }
}

/// A secret is read from a file, an environment variable or standard input,
/// never from an argument, where other processes and the shell history
/// would see it.
fn resolve_secret(
    secret_file: Option<&std::path::Path>,
    secret_env: Option<&String>,
    _secret_stdin: bool,
) -> Result<String> {
    if let Some(path) = secret_file {
        let secret = std::fs::read_to_string(path)
            .with_context(|| format!("read secret from {}", path.display()))?;
        let secret = secret.trim().to_owned();
        if secret.is_empty() {
            anyhow::bail!("secret file {} is empty", path.display());
        }
        return Ok(secret);
    }
    if let Some(name) = secret_env {
        return std::env::var(name)
            .with_context(|| format!("environment variable {name} is not set"))
            .and_then(|value| {
                if value.is_empty() {
                    anyhow::bail!("environment variable {name} is empty")
                } else {
                    Ok(value)
                }
            });
    }
    let mut secret = String::new();
    std::io::stdin()
        .read_to_string(&mut secret)
        .context("read secret from stdin")?;
    let secret = secret.trim().to_owned();
    if secret.is_empty() {
        anyhow::bail!("no secret provided on stdin");
    }
    Ok(secret)
}

/// Brokered unless the command asked for a retrievable credential.
fn exposure(retrievable: bool) -> api::CredentialExposure {
    if retrievable {
        api::CredentialExposure::Retrievable
    } else {
        api::CredentialExposure::Brokered
    }
}

async fn credential_put(args: CredentialPutArgs, vault: Option<&str>) -> Result<()> {
    let secret = resolve_secret(
        args.secret_file.as_deref(),
        args.secret_env.as_ref(),
        args.secret_stdin,
    )?;
    let api = api_for(vault);
    let response = api
        .put_credential(api::CredentialPutParams {
            vault: api.vault().await?,
            credential_id: args.credential_id.clone(),
            provider_id: args.provider_id.clone(),
            exposure: exposure(args.retrievable),
            secret: Some(secret),
            display_name: args.display_name.clone(),
            subject_hint: args.subject_hint.clone(),
            scopes: args.scopes.clone(),
            audience: args.audience.clone(),
            expires_at_ms: args.expires_at_ms,
            metadata: None,
            dry_run: args.dry_run,
        })
        .await
        .map_err(crate::api_client::api_error)?;
    print_put(&response, args.dry_run, args.json, vault)
}

/// Replace only the secret: the credential is declared again with the
/// settings it has and the new secret.
async fn credential_replace(args: CredentialReplaceArgs, vault: Option<&str>) -> Result<()> {
    let secret = resolve_secret(
        args.secret_file.as_deref(),
        args.secret_env.as_ref(),
        args.secret_stdin,
    )?;
    let api = api_for(vault);
    let current = api
        .read_credential(api::CredentialReadParams {
            vault: api.vault().await?,
            credential_id: args.credential_id.clone(),
        })
        .await
        .map_err(crate::api_client::api_error)?
        .credential;
    let response = api
        .put_credential(api::CredentialPutParams {
            vault: api.vault().await?,
            credential_id: current.credential_id,
            provider_id: Some(current.provider_id),
            exposure: current.exposure,
            secret: Some(secret),
            display_name: current.display_name,
            subject_hint: current.subject_hint,
            scopes: current.scopes,
            audience: current.audience,
            // The old secret's expiry is not carried over.
            expires_at_ms: args.expires_at_ms,
            metadata: Some(current.metadata),
            dry_run: false,
        })
        .await
        .map_err(crate::api_client::api_error)?;
    if args.json {
        println!("{}", serde_json::to_string_pretty(&response)?);
        return Ok(());
    }
    print_credential(&response.credential, vault);
    Ok(())
}

fn print_put(
    response: &api::CredentialPutResponse,
    dry_run: bool,
    json: bool,
    vault: Option<&str>,
) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string_pretty(response)?);
        return Ok(());
    }
    println!(
        "{}",
        match (dry_run, response.created, response.secret_replaced) {
            (false, true, _) => "Credential created.",
            (false, false, true) => "Credential now holds the supplied secret.",
            (false, false, false) => "Credential is as declared.",
            (true, true, _) => "Would create the credential.",
            (true, false, true) => "Would replace the credential's secret.",
            (true, false, false) => "Would not replace the credential's secret.",
        }
    );
    print_credential(&response.credential, vault);
    Ok(())
}

async fn credential_list(args: CredentialListArgs, vault: Option<&str>) -> Result<()> {
    refuse_attached_with_vault(args.include_attached, vault)?;
    let api = api_for(vault);
    let status = args.status.map(api::CredentialStatus::from);
    let (credentials, names) = if args.include_attached {
        let vaults = universe_vaults(&api).await?;
        let names = vault_names(&vaults);
        let credentials = vaults
            .into_iter()
            .flat_map(|vault| vault.credentials)
            .filter(|credential| status.is_none_or(|status| credential.status == status))
            .collect();
        (credentials, Some(names))
    } else {
        let response = api
            .list_credentials(api::CredentialListParams {
                vault: api.vault().await?,
                status,
            })
            .await
            .map_err(crate::api_client::api_error)?;
        (response.credentials, None)
    };
    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&api::CredentialListResponse { credentials })?
        );
        return Ok(());
    }
    let mut rows = credentials
        .iter()
        .map(credential_row)
        .collect::<Result<Vec<_>>>()?;
    let mut columns = vec![
        ("credentialId", "ID"),
        ("displayName", "NAME"),
        ("providerKind", "KIND"),
        ("status", "STATUS"),
        ("subjectHint", "SUBJECT"),
    ];
    if let Some(names) = names {
        name_vaults(&mut rows, &names);
        columns.push(("vault", "VAULT"));
    }
    crate::output::table(&rows, &columns, "No credentials found.")
}

/// Only a universe has attached vaults; a shared vault lists its own.
fn refuse_attached_with_vault(include_attached: bool, vault: Option<&str>) -> Result<()> {
    anyhow::ensure!(
        !(include_attached && vault.is_some()),
        "--include-attached lists the shared vaults a universe uses; leave out --vault to list them"
    );
    Ok(())
}

/// The selected universe's vaults in lookup order, with what each holds.
async fn universe_vaults(api: &HttpAgentApi) -> Result<Vec<api::UniverseVaultView>> {
    Ok(api
        .request::<_, api::UniverseVaultListResponse>(
            api::METHOD_VAULTS_LIST,
            api::UniverseVaultListParams {},
        )
        .await
        .map_err(crate::api_client::api_error)?
        .vaults)
}

/// Names for a universe's vaults, by UUID: a shared vault's handle, and
/// `(own)` for the universe's own vault.
fn vault_names(vaults: &[api::UniverseVaultView]) -> std::collections::BTreeMap<String, String> {
    vaults
        .iter()
        .map(|vault| {
            let name = if vault.own {
                "(own)".to_owned()
            } else {
                vault
                    .handle
                    .clone()
                    .unwrap_or_else(|| vault.vault_id.clone())
            };
            (vault.vault_id.clone(), name)
        })
        .collect()
}

/// Show each row's vault by name where one is known.
fn name_vaults(rows: &mut [serde_json::Value], names: &std::collections::BTreeMap<String, String>) {
    for row in rows {
        if let Some(name) = row["vault"].as_str().and_then(|id| names.get(id)) {
            row["vault"] = serde_json::Value::String(name.clone());
        }
    }
}

/// A token credential declared without its secret is active but unusable
/// until one is set; the list says so beside its status.
fn credential_row(credential: &api::CredentialView) -> Result<serde_json::Value> {
    let mut row = serde_json::to_value(credential)?;
    if lacks_secret(credential) {
        let status = row["status"].as_str().unwrap_or_default().to_owned();
        row["status"] = serde_json::Value::String(format!("{status} (no secret)"));
    }
    Ok(row)
}

/// A token credential holds its secret; other kinds obtain theirs on demand.
fn lacks_secret(credential: &api::CredentialView) -> bool {
    credential.provider_kind == api::CredentialProviderKind::StaticToken && !credential.has_secret
}

async fn credential_read(args: CredentialReadArgs, vault: Option<&str>) -> Result<()> {
    let api = api_for(vault);
    let response = api
        .read_credential(api::CredentialReadParams {
            vault: api.vault().await?,
            credential_id: args.credential_id,
        })
        .await
        .map_err(crate::api_client::api_error)?;
    if args.json {
        println!("{}", serde_json::to_string_pretty(&response)?);
        return Ok(());
    }
    print_credential(&response.credential, vault);
    Ok(())
}

async fn credential_revoke(args: CredentialRevokeArgs, vault: Option<&str>) -> Result<()> {
    let api = api_for(vault);
    let response = api
        .revoke_credential(api::CredentialRevokeParams {
            vault: api.vault().await?,
            credential_id: args.credential_id,
        })
        .await
        .map_err(crate::api_client::api_error)?;
    if args.json {
        println!("{}", serde_json::to_string_pretty(&response)?);
        return Ok(());
    }
    print_credential(&response.credential, vault);
    Ok(())
}

fn resolve_private_key(args: &CredentialGithubAppAddArgs) -> Result<String> {
    if let Some(path) = &args.private_key_file {
        let key = std::fs::read_to_string(path)
            .with_context(|| format!("read private key from {}", path.display()))?;
        if key.trim().is_empty() {
            anyhow::bail!("private key file {} is empty", path.display());
        }
        return Ok(key);
    }
    if let Some(name) = &args.private_key_env {
        let key = std::env::var(name)
            .with_context(|| format!("environment variable {name} is not set"))?;
        if key.is_empty() {
            anyhow::bail!("environment variable {name} is empty");
        }
        return Ok(key);
    }
    let mut key = String::new();
    std::io::stdin()
        .read_to_string(&mut key)
        .context("read private key from stdin")?;
    if key.trim().is_empty() {
        anyhow::bail!("no private key provided on stdin");
    }
    Ok(key)
}

fn resolve_model_api_key(args: &CredentialModelPutArgs) -> Result<String> {
    if let Some(path) = &args.api_key_file {
        let key = std::fs::read_to_string(path)
            .with_context(|| format!("read API key from {}", path.display()))?;
        let key = key.trim().to_owned();
        if key.is_empty() {
            anyhow::bail!("API key file {} is empty", path.display());
        }
        return Ok(key);
    }
    if let Some(name) = &args.api_key_env {
        let key = std::env::var(name)
            .with_context(|| format!("environment variable {name} is not set"))?;
        if key.is_empty() {
            anyhow::bail!("environment variable {name} is empty");
        }
        return Ok(key);
    }
    let mut key = String::new();
    std::io::stdin()
        .read_to_string(&mut key)
        .context("read API key from stdin")?;
    let key = key.trim().to_owned();
    if key.is_empty() {
        anyhow::bail!("no API key provided on stdin");
    }
    Ok(key)
}

async fn model_put(args: CredentialModelPutArgs, vault: Option<&str>) -> Result<()> {
    // The runtime refuses a shared-vault model provider that uses an OAuth
    // credential.
    anyhow::ensure!(
        !(vault.is_some() && args.credential_id.is_some()),
        "a model provider in a shared vault takes an API key or no authentication; one that uses an OAuth credential (--credential) is declared on a universe (leave out --vault)"
    );
    let has_key_source =
        args.api_key_file.is_some() || args.api_key_env.is_some() || args.api_key_stdin;
    let secret = if has_key_source {
        Some(resolve_model_api_key(&args)?)
    } else {
        None
    };
    let endpoint = args
        .base_url
        .as_ref()
        .map(|url| -> Result<api::ModelEndpointConfig> {
            if args.api_kinds.is_empty() {
                anyhow::bail!("--base-url requires at least one --api-kind");
            }
            let headers = request_headers_from_args(&args.headers, &args.header_credentials)?;
            Ok(api::ModelEndpointConfig {
                base_url: url.clone(),
                headers,
                api_kinds: args.api_kinds.clone(),
            })
        })
        .transpose()?;
    let config = if let Some(credential_id) = &args.credential_id {
        api::CredentialProviderConfigInput::ModelOAuth {
            credential_id: credential_id.clone(),
            audience: args.audience.clone(),
            endpoint,
        }
    } else if args.no_auth {
        api::CredentialProviderConfigInput::ModelEndpoint {
            endpoint: endpoint.context("--no-auth requires --base-url")?,
        }
    } else {
        api::CredentialProviderConfigInput::ModelApiKey { endpoint }
    };
    let api = api_for(vault);
    let response: api::CredentialProviderPutResponse = api
        .request(
            api::METHOD_PROVIDERS_PUT,
            api::CredentialProviderPutParams {
                vault: api.vault().await?,
                provider_id: api::model_provider_registry_id(&args.provider_id),
                display_name: args.display_name.clone(),
                config,
                secret,
                clear_secret: args.clear_secret,
                bindable: args.bindable(),
                dry_run: args.dry_run,
            },
        )
        .await
        .map_err(crate::api_client::api_error)?;
    if args.json {
        println!("{}", serde_json::to_string_pretty(&response)?);
        return Ok(());
    }
    print_provider(&response.provider);
    println!();
    println!(
        "{}",
        match (
            response.created,
            response.secret_replaced,
            args.clear_secret,
            args.dry_run,
        ) {
            (true, _, _, false) => "Created.",
            (true, _, _, true) => "Would be created.",
            (false, true, true, false) => "Updated; the stored API key was removed.",
            (false, true, true, true) => "Would be updated; the stored API key would be removed.",
            (false, true, false, false) => "Updated; the stored API key was replaced.",
            (false, true, false, true) => "Would be updated; the stored API key would be replaced.",
            (false, false, _, false) => "Declared; the API key is unchanged.",
            (false, false, _, true) => "Settings would be applied; the API key is unchanged.",
        }
    );
    if lacks_api_key(&response.provider) {
        println!(
            "{}",
            no_api_key_notice(&response.provider.provider_id, vault)
        );
    }
    Ok(())
}

/// A model API key provider declared without its key is active but every
/// use of it fails until one is set.
fn lacks_api_key(provider: &api::CredentialProviderView) -> bool {
    provider.provider_kind == api::CredentialProviderKind::ModelApiKey && !provider.has_secret
}

/// No command sets only a provider's key: `put` with a key source declares
/// its settings too, so the notice says so. `vault` is the shared vault the
/// provider is in, as the command addressed it.
fn no_api_key_notice(provider_id: &str, vault: Option<&str>) -> String {
    let provider_id = provider_id.strip_prefix("model:").unwrap_or(provider_id);
    match vault {
        Some(vault) => format!(
            "No API key yet: runs using this provider fail until one is set with `lightspeed models provider put {provider_id} --vault {vault}` and an API key source, which declares its other settings too."
        ),
        None => format!(
            "No API key yet: runs using this provider fail until one is set under Models, or with `lightspeed models provider put {provider_id}` and an API key source, which declares its other settings too."
        ),
    }
}

/// The list says beside its status that a provider has no API key yet.
fn model_provider_row(provider: &api::CredentialProviderView) -> Result<serde_json::Value> {
    let mut row = serde_json::to_value(provider)?;
    if lacks_api_key(provider) {
        let status = row["status"].as_str().unwrap_or_default().to_owned();
        row["status"] = serde_json::Value::String(format!("{status} (no API key)"));
    }
    Ok(row)
}

async fn model_list(args: CredentialModelListArgs, vault: Option<&str>) -> Result<()> {
    refuse_attached_with_vault(args.include_attached, vault)?;
    let api = api_for(vault);
    let (listed, names) = if args.include_attached {
        let vaults = universe_vaults(&api).await?;
        let names = vault_names(&vaults);
        let providers = vaults
            .into_iter()
            .flat_map(|vault| vault.providers)
            .collect();
        (providers, Some(names))
    } else {
        let response = api
            .list_credential_providers(api::CredentialProviderListParams {
                vault: api.vault().await?,
            })
            .await
            .map_err(crate::api_client::api_error)?;
        (response.providers, None)
    };
    let providers: Vec<_> = listed
        .iter()
        .filter(|provider| {
            matches!(
                provider.provider_kind,
                api::CredentialProviderKind::ModelApiKey
                    | api::CredentialProviderKind::ModelOAuth
                    | api::CredentialProviderKind::ModelEndpoint
            )
        })
        .collect();
    if args.json {
        println!("{}", serde_json::to_string_pretty(&providers)?);
        return Ok(());
    }
    let mut rows = providers
        .into_iter()
        .map(model_provider_row)
        .collect::<Result<Vec<_>>>()?;
    let mut columns = vec![
        ("providerId", "ID"),
        ("displayName", "NAME"),
        ("providerKind", "KIND"),
        ("status", "STATUS"),
    ];
    if let Some(names) = names {
        name_vaults(&mut rows, &names);
        columns.push(("vault", "VAULT"));
    }
    crate::output::table(&rows, &columns, "No model providers configured.")
}

async fn model_read(args: CredentialModelRemoveArgs, vault: Option<&str>) -> Result<()> {
    let provider = read_model_provider(&api_for(vault), &args.provider_id).await?;
    crate::output::show(args.json, &provider)?;
    if !args.json && lacks_api_key(&provider) {
        println!("{}", no_api_key_notice(&provider.provider_id, vault));
    }
    Ok(())
}
async fn read_model_provider(
    client: &HttpAgentApi,
    id: &str,
) -> Result<api::CredentialProviderView> {
    let provider = client
        .read_credential_provider(api::CredentialProviderReadParams {
            vault: client.vault().await?,
            provider_id: api::model_provider_registry_id(id),
        })
        .await?
        .provider;
    anyhow::ensure!(
        matches!(
            provider.config,
            api::CredentialProviderConfigView::ModelApiKey { .. }
                | api::CredentialProviderConfigView::ModelOAuth { .. }
                | api::CredentialProviderConfigView::ModelEndpoint { .. }
        ),
        "{id} is not a model-provider connection"
    );
    Ok(provider)
}

async fn model_remove(args: CredentialModelRemoveArgs, vault: Option<&str>) -> Result<()> {
    let api = api_for(vault);
    read_model_provider(&api, &args.provider_id).await?;
    let response = api
        .delete_credential_provider(api::CredentialProviderDeleteParams {
            vault: api.vault().await?,
            provider_id: api::model_provider_registry_id(&args.provider_id),
        })
        .await
        .map_err(crate::api_client::api_error)?;
    if args.json {
        println!("{}", serde_json::to_string_pretty(&response)?);
        return Ok(());
    }
    println!("Deleted model provider {}.", response.provider.provider_id);
    Ok(())
}

async fn github_app_add(args: CredentialGithubAppAddArgs, vault: Option<&str>) -> Result<()> {
    let private_key = resolve_private_key(&args)?;
    let api = api_for(vault);
    let response = api
        .create_credential_provider(api::CredentialProviderCreateParams {
            vault: api.vault().await?,
            provider_id: args.provider_id.clone(),
            display_name: args.display_name.clone(),
            config: api::CredentialProviderConfigInput::GitHubApp {
                app_id: args.app_id.clone(),
                api_base_url: args.api_base_url.clone(),
            },
            secret: Some(private_key),
            bindable: None,
        })
        .await
        .map_err(crate::api_client::api_error)?;
    if args.json {
        println!("{}", serde_json::to_string_pretty(&response)?);
        return Ok(());
    }
    print_provider(&response.provider);
    Ok(())
}

async fn github_app_list(args: CredentialGithubAppListArgs, vault: Option<&str>) -> Result<()> {
    let providers = api_for(vault)
        .list_credential_providers(api::CredentialProviderListParams::default())
        .await?
        .providers;
    let providers: Vec<_> = providers
        .into_iter()
        .filter(|provider| {
            matches!(
                provider.config,
                api::CredentialProviderConfigView::GitHubApp { .. }
            )
        })
        .collect();
    if args.json {
        crate::output::show(true, &providers)
    } else {
        crate::output::table(
            &providers,
            &[
                ("providerId", "ID"),
                ("displayName", "NAME"),
                ("status", "STATUS"),
            ],
            "No GitHub Apps configured.",
        )
    }
}

async fn github_app_read(args: CredentialGithubAppReadArgs, vault: Option<&str>) -> Result<()> {
    let api = api_for(vault);
    let current = api
        .read_credential_provider(api::CredentialProviderReadParams {
            vault: api.vault().await?,
            provider_id: args.provider_id.clone(),
        })
        .await?
        .provider;
    anyhow::ensure!(
        matches!(
            current.config,
            api::CredentialProviderConfigView::GitHubApp { .. }
        ),
        "{} is not a GitHub App provider",
        args.provider_id
    );
    let response = api
        .read_credential_provider(api::CredentialProviderReadParams {
            vault: api.vault().await?,
            provider_id: args.provider_id,
        })
        .await
        .map_err(crate::api_client::api_error)?;
    if args.json {
        println!("{}", serde_json::to_string_pretty(&response)?);
        return Ok(());
    }
    print_provider(&response.provider);
    Ok(())
}

async fn github_app_remove(args: CredentialGithubAppRemoveArgs, vault: Option<&str>) -> Result<()> {
    let api = api_for(vault);
    let current = api
        .read_credential_provider(api::CredentialProviderReadParams {
            vault: api.vault().await?,
            provider_id: args.provider_id.clone(),
        })
        .await?
        .provider;
    anyhow::ensure!(
        matches!(
            current.config,
            api::CredentialProviderConfigView::GitHubApp { .. }
        ),
        "{} is not a GitHub App provider",
        args.provider_id
    );
    let response = api
        .delete_credential_provider(api::CredentialProviderDeleteParams {
            vault: api.vault().await?,
            provider_id: args.provider_id,
        })
        .await
        .map_err(crate::api_client::api_error)?;
    if args.json {
        println!("{}", serde_json::to_string_pretty(&response)?);
        return Ok(());
    }
    println!("Deleted GitHub App {}.", response.provider.provider_id);
    Ok(())
}

async fn github_installation_list(
    args: CredentialGithubInstallationListArgs,
    vault: Option<&str>,
) -> Result<()> {
    let api = api_for(vault);
    let response = api
        .list_provider_installations(api::ProviderInstallationListParams {
            vault: api.vault().await?,
            provider_id: args.provider_id,
        })
        .await
        .map_err(crate::api_client::api_error)?;
    if args.json {
        println!("{}", serde_json::to_string_pretty(&response)?);
        return Ok(());
    }
    crate::output::table(
        &response.installations,
        &[
            ("installationId", "ID"),
            ("accountLogin", "ACCOUNT"),
            ("repositorySelection", "REPOSITORIES"),
        ],
        "No GitHub installations found.",
    )
}

async fn github_installation_connect(
    args: CredentialGithubInstallationConnectArgs,
    vault: Option<&str>,
) -> Result<()> {
    let api = api_for(vault);
    let response = api
        .connect_provider_installation(api::ProviderInstallationConnectParams {
            vault: api.vault().await?,
            exposure: exposure(args.retrievable),
            provider_id: args.provider_id,
            installation_id: args.installation_id,
            account: args.account,
            credential_id: args.credential_id,
            display_name: args.display_name,
        })
        .await
        .map_err(crate::api_client::api_error)?;
    if args.json {
        println!("{}", serde_json::to_string_pretty(&response)?);
        return Ok(());
    }
    print_credential(&response.credential, vault);
    Ok(())
}

fn print_provider(provider: &api::CredentialProviderView) {
    crate::output::show(false, provider).expect("serializable credential metadata");
}

fn print_credential(credential: &api::CredentialView, vault: Option<&str>) {
    crate::output::show(false, credential).expect("serializable credential metadata");
    if lacks_secret(credential) {
        println!("{}", no_secret_notice(&credential.credential_id, vault));
    }
}

/// `vault` is the shared vault the credential is in, as the command
/// addressed it; the suggested command addresses it the same way.
fn no_secret_notice(credential_id: &str, vault: Option<&str>) -> String {
    match vault {
        Some(vault) => format!(
            "No secret yet: anything using this credential fails until one is set with `lightspeed credential replace {credential_id} --vault {vault}`."
        ),
        None => format!(
            "No secret yet: anything using this credential fails until one is set in the UI or with `lightspeed credential replace {credential_id}`."
        ),
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;

    #[derive(Parser)]
    struct StoredCommand {
        #[command(subcommand)]
        command: StoredCredentialCommand,
    }

    #[derive(Parser)]
    struct ModelCommand {
        #[command(subcommand)]
        command: CredentialModelCommand,
    }

    #[derive(Parser)]
    struct Credential {
        #[command(flatten)]
        args: CredentialArgs,
    }

    #[derive(Parser)]
    struct Models {
        #[command(flatten)]
        args: CredentialModelArgs,
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_model_provider_in_a_shared_vault_takes_no_sign_in_credential() {
        let parsed = Models::try_parse_from([
            "models",
            "put",
            "router",
            "--credential",
            "router-login",
            "--vault",
            "research-shared",
        ])
        .expect("parse");
        let error = model(parsed.args).await.unwrap_err().to_string();
        assert!(
            error.starts_with(
                "a model provider in a shared vault takes an API key or no authentication"
            ),
            "{error}"
        );
        assert!(error.contains("--credential"), "{error}");
    }

    #[test]
    fn model_header_flags_build_literal_and_credential_headers() {
        let parsed = ModelCommand::try_parse_from([
            "models",
            "put",
            "router",
            "--no-auth",
            "--base-url",
            "https://router.example/v1",
            "--api-kind",
            "openai:completions",
            "--header",
            "X-Title=Lightspeed",
            "--header-credential",
            "X-Api-Key=cred_router",
        ])
        .expect("parse");
        let CredentialModelCommand::Put(put) = parsed.command else {
            panic!("expected put");
        };
        let headers =
            request_headers_from_args(&put.headers, &put.header_credentials).expect("headers");
        assert_eq!(
            headers.get("X-Title"),
            Some(&api::RequestHeader::Literal {
                value: "Lightspeed".to_owned(),
            })
        );
        assert_eq!(
            headers.get("X-Api-Key"),
            Some(&api::RequestHeader::Credential {
                credential_id: "cred_router".to_owned(),
                vault: None,
            })
        );

        // Headers belong to an endpoint.
        assert!(
            ModelCommand::try_parse_from([
                "models",
                "put",
                "router",
                "--api-key-stdin",
                "--header-credential",
                "X-Api-Key=cred_router",
            ])
            .is_err()
        );
    }

    #[test]
    fn credential_replace_needs_one_secret_source_and_takes_no_secret_argument() {
        let parsed = StoredCommand::try_parse_from([
            "credentials",
            "replace",
            "cred_upstream",
            "--secret-file",
            "/run/secrets/upstream",
        ])
        .expect("parse");
        let StoredCredentialCommand::Replace(args) = parsed.command else {
            panic!("expected replace");
        };
        assert_eq!(args.credential_id, "cred_upstream");
        // A secret is never an argument: other processes and the shell
        // history would see it.
        assert!(
            StoredCommand::try_parse_from([
                "credentials",
                "replace",
                "cred_upstream",
                "--secret",
                "plaintext",
            ])
            .is_err()
        );

        assert!(
            StoredCommand::try_parse_from(["credentials", "replace", "cred_upstream"]).is_err(),
            "a secret source is required"
        );
        assert!(
            StoredCommand::try_parse_from([
                "credentials",
                "replace",
                "cred_upstream",
                "--secret-env",
                "UPSTREAM_TOKEN",
                "--secret-stdin",
            ])
            .is_err(),
            "secret sources are exclusive"
        );
    }

    #[test]
    fn a_credential_is_brokered_unless_declared_retrievable() {
        let put = |extra: &[&str]| {
            let mut argv = vec![
                "credentials",
                "put",
                "repo-token",
                "--secret-env",
                "REPO_TOKEN",
            ];
            argv.extend_from_slice(extra);
            let StoredCredentialCommand::Put(args) =
                StoredCommand::try_parse_from(argv).expect("parse").command
            else {
                panic!("expected put");
            };
            exposure(args.retrievable)
        };
        assert_eq!(put(&[]), api::CredentialExposure::Brokered);
        assert_eq!(
            put(&["--retrievable"]),
            api::CredentialExposure::Retrievable
        );
    }

    #[test]
    fn a_model_provider_without_its_key_says_so() {
        let provider = |kind: &str, config: serde_json::Value, has_secret: bool| {
            serde_json::from_value::<api::CredentialProviderView>(serde_json::json!({
                "providerId": "model:openai",
                "vault": "00000000-0000-0000-0000-000000000001",
                "bindable": true,
                "providerKind": kind,
                "config": config,
                "hasSecret": has_secret,
                "status": "active",
                "createdAtMs": 1,
                "updatedAtMs": 1,
            }))
            .expect("view")
        };

        let unset = provider(
            "modelApiKey",
            serde_json::json!({ "type": "modelApiKey" }),
            false,
        );
        assert!(lacks_api_key(&unset));
        assert_eq!(
            model_provider_row(&unset).unwrap()["status"],
            "active (no API key)"
        );
        assert!(
            no_api_key_notice(&unset.provider_id, None)
                .contains("`lightspeed models provider put openai`")
        );
        // A provider in a shared vault is set through the vault.
        assert!(
            no_api_key_notice(&unset.provider_id, Some("research-shared"))
                .contains("`lightspeed models provider put openai --vault research-shared`")
        );

        // One with a key, or one that takes none, reads as before.
        let endpoint = serde_json::json!({
            "type": "modelEndpoint",
            "endpoint": { "baseUrl": "http://127.0.0.1:1/v1", "apiKinds": ["openai:completions"] },
        });
        for view in [
            provider(
                "modelApiKey",
                serde_json::json!({ "type": "modelApiKey" }),
                true,
            ),
            provider("modelEndpoint", endpoint, false),
        ] {
            assert!(!lacks_api_key(&view));
            assert_eq!(model_provider_row(&view).unwrap()["status"], "active");
        }
    }

    #[test]
    fn a_token_credential_without_a_secret_says_so() {
        let credential = |kind: &str, has_secret: bool| -> api::CredentialView {
            serde_json::from_value(serde_json::json!({
                "credentialId": "tracker-token",
                "vault": "00000000-0000-0000-0000-000000000001",
                "providerId": "static",
                "providerKind": kind,
                "exposure": "brokered",
                "createdBy": { "kind": "local" },
                "hasSecret": has_secret,
                "hasRefreshToken": false,
                "status": "active",
                "leaseCount": 0,
                "createdAtMs": 1,
                "updatedAtMs": 1,
            }))
            .expect("view")
        };

        let unset = credential("staticToken", false);
        assert!(lacks_secret(&unset));
        assert_eq!(
            credential_row(&unset).unwrap()["status"],
            "active (no secret)"
        );
        assert!(
            no_secret_notice("tracker-token", None)
                .contains("lightspeed credential replace tracker-token`")
        );
        assert!(
            no_secret_notice("tracker-token", Some("research-shared"))
                .contains("`lightspeed credential replace tracker-token --vault research-shared`")
        );

        // A credential with a secret, or one that mints its token on demand,
        // reads as before.
        for view in [
            credential("staticToken", true),
            credential("gitHubApp", false),
        ] {
            assert!(!lacks_secret(&view));
            assert_eq!(credential_row(&view).unwrap()["status"], "active");
        }
    }
}
