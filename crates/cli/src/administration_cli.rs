use crate::{api_client::HttpAgentApi, connection};
use anyhow::{Context, Result};
use clap::{Args, Subcommand};

#[derive(Debug, Args)]
pub struct UniverseArgs {
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: UniverseCommand,
}
#[derive(Debug, Subcommand)]
enum UniverseCommand {
    /// List, give and remove this universe's roles for people and service
    /// users, through Platform. Group access is declared in documents.
    Access(crate::platform_cli::AccessArgs),
    /// List universes; * marks the active universe for this invocation.
    List {
        /// Show permanent records of deleted universes.
        #[arg(long)]
        deleted: bool,
        #[arg(long, value_parser = parse_metadata_pair)]
        metadata: Vec<(String, String)>,
    },
    /// Fence the universe immediately and remove its resources in the background.
    Delete {
        target: String,
        /// Wait for completion, optionally up to a duration (default: 5m).
        #[arg(long, num_args = 0..=1, default_missing_value = "5m", value_parser = crate::session_cli::parse_duration_ms)]
        wait: Option<u64>,
        /// Skip typing the universe handle to confirm deletion.
        #[arg(long)]
        yes: bool,
    },
    /// Show the active universe's UUID and current handle.
    Status,
    /// Persist this connection's universe selection.
    Use { target: String },
    /// Create a runtime universe; does not change the selected universe.
    Create {
        #[arg(long)]
        id: Option<uuid::Uuid>,
        /// The universe's deployment-unique name; derived from the UUID when
        /// omitted.
        #[arg(long)]
        handle: Option<String>,
        #[arg(long, value_parser = crate::session_cli::parse_duration_ms)]
        expires_in: Option<u64>,
        #[arg(long, value_parser = parse_metadata_pair)]
        metadata: Vec<(String, String)>,
        /// Set deletion protection; Platform defaults to the organization policy.
        #[arg(long, num_args = 0..=1, default_missing_value = "true")]
        protected: Option<bool>,
        /// Human-readable name for Platform provisioning.
        #[arg(long)]
        name: Option<String>,
        /// A shared vault the universe uses, by handle or UUID. Repeat for
        /// several, in lookup order after the universe's own vault. Direct
        /// runtime connections only.
        #[arg(long = "vault", value_name = "VAULT")]
        vaults: Vec<String>,
        #[command(flatten)]
        owner: crate::platform_cli::InitialOwnerArgs,
    },
    /// Archive a Platform universe without deleting runtime resources.
    Archive { target: String },
    /// Restore an archived Platform universe.
    Restore { target: String },
    /// Prevent deletion until explicitly unprotected.
    Protect { target: String },
    /// Clear deletion protection before deleting or setting expiry.
    Unprotect { target: String },
    /// Set expiry relative to now, or clear it with never.
    SetExpiry { target: String, duration: String },
    /// Manage descriptive metadata.
    Metadata {
        #[command(subcommand)]
        command: UniverseMetadataCommand,
    },
    /// Read a universe and its resource counts.
    Read { target: String },
    /// Rename a universe. Requests and URLs that use the previous handle
    /// stop reaching it.
    SetHandle { target: String, handle: String },
    /// Read or set the vaults a universe uses: its own vault, then the
    /// shared vaults its credentials and model providers are also looked up
    /// in. Direct runtime connections only.
    #[command(visible_alias = "vault")]
    Vaults {
        #[command(subcommand)]
        command: UniverseVaultsCommand,
    },
}
#[derive(Debug, Subcommand)]
enum UniverseVaultsCommand {
    /// List the universe's vaults in lookup order.
    Read { target: String },
    /// Replace the universe's shared vaults, by handle or UUID, in lookup
    /// order after its own vault. No vaults detaches every shared vault.
    /// Refused while one of the universe's MCP servers or environment
    /// bindings still uses a vault that would be removed.
    Set {
        target: String,
        #[arg(value_name = "VAULT")]
        vaults: Vec<String>,
    },
}
#[derive(Debug, Subcommand)]
enum UniverseMetadataCommand {
    /// Replace the complete metadata map; no entries clears it.
    Put {
        target: String,
        #[arg(value_parser = parse_metadata_pair)]
        metadata: Vec<(String, String)>,
    },
}
pub(crate) fn parse_metadata_pair(raw: &str) -> Result<(String, String), String> {
    raw.split_once('=')
        .filter(|(key, _)| !key.is_empty())
        .map(|(key, value)| (key.into(), value.into()))
        .ok_or_else(|| "metadata must be key=value".into())
}
fn expiry_after(duration: u64) -> Result<u64> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_millis();
    let expiry = u64::try_from(now)?
        .checked_add(duration)
        .context("expiry is out of range")?;
    anyhow::ensure!(
        duration > 0 && expiry <= i64::MAX as u64,
        "expiry is out of range"
    );
    Ok(expiry)
}

pub async fn universe(args: UniverseArgs) -> Result<()> {
    let active = connection::ACTIVE.get().context("no connection")?;
    let client = HttpAgentApi::from_active();
    match args.command {
        UniverseCommand::Access(args) => crate::platform_cli::access(args).await?,
        UniverseCommand::Use { target } => {
            let id = connection::resolve_universe(active, &target).await?;
            connection::select_universe(active, id.clone())?;
            if args.json {
                print_json(&serde_json::json!({"universeId":id,"connection":active.name}))?;
            } else {
                println!("Selected universe {id}.");
            }
        }
        UniverseCommand::Status => {
            let status = connection::universe_status(active).await?;
            if args.json {
                print_json(&status)?;
            } else {
                status.print("Universe");
            }
        }
        UniverseCommand::List {
            deleted: true,
            metadata,
        } => {
            let metadata: std::collections::BTreeMap<_, _> = metadata.into_iter().collect();
            let mut after = None;
            let mut universes = Vec::new();
            loop {
                let response: api::DeploymentDeletedUniversesListResponse = client
                    .request(
                        api::METHOD_DEPLOYMENT_UNIVERSES_DELETED_LIST,
                        api::DeploymentDeletedUniversesListParams { after },
                    )
                    .await?;
                universes.extend(response.universes.into_iter().filter(|universe| {
                    metadata
                        .iter()
                        .all(|(key, value)| universe.metadata.get(key) == Some(value))
                }));
                after = response.next_after;
                if after.is_none() {
                    break;
                }
            }
            if args.json {
                print_json(&serde_json::json!({ "universes": universes }))?;
            } else {
                for universe in universes {
                    println!(
                        "{}  {}  deleted {}",
                        universe.universe_id, universe.handle, universe.deleted_at_ms
                    );
                }
            }
        }
        UniverseCommand::Delete { target, wait, yes } => {
            let read = client
                .request::<_, api::DeploymentUniverseReadResponse>(
                    api::METHOD_DEPLOYMENT_UNIVERSES_READ,
                    api::DeploymentUniverseReadParams {
                        universe: target.clone(),
                    },
                )
                .await;
            let (id, handle) = match read {
                Ok(response) => (response.universe.universe_id, response.universe.handle),
                Err(error) if error.kind == api::AgentApiErrorKind::Gone => {
                    let record = error
                        .deleted_universe
                        .context("gone response lacks deleted universe record")?;
                    let response = api::DeploymentUniverseDeleteResponse {
                        universe_id: record.universe_id,
                        state: api::UniverseDeletionState::Deleted,
                    };
                    crate::output::show(args.json, &response)?;
                    return Ok(());
                }
                Err(error) => return Err(error.into()),
            };
            if !yes {
                use std::io::{IsTerminal as _, Write as _};
                anyhow::ensure!(
                    std::io::stdin().is_terminal(),
                    "universe deletion requires --yes when stdin is not a terminal"
                );
                eprint!("Type {handle} to permanently delete this universe: ");
                std::io::stderr().flush()?;
                let mut confirmation = String::new();
                std::io::stdin().read_line(&mut confirmation)?;
                anyhow::ensure!(
                    confirmation.trim() == handle,
                    "universe deletion cancelled: handle did not match"
                );
            }
            let mut response: api::DeploymentUniverseDeleteResponse = client
                .request(
                    api::METHOD_DEPLOYMENT_UNIVERSES_DELETE,
                    api::DeploymentUniverseDeleteParams {
                        universe: id.clone(),
                    },
                )
                .await?;
            if let Some(wait_ms) = wait {
                let deadline =
                    tokio::time::Instant::now() + std::time::Duration::from_millis(wait_ms);
                while response.state != api::UniverseDeletionState::Deleted {
                    match client
                        .request::<_, api::DeploymentUniverseReadResponse>(
                            api::METHOD_DEPLOYMENT_UNIVERSES_READ,
                            api::DeploymentUniverseReadParams {
                                universe: id.clone(),
                            },
                        )
                        .await
                    {
                        Err(error) if error.kind == api::AgentApiErrorKind::Gone => {
                            response.state = api::UniverseDeletionState::Deleted;
                            break;
                        }
                        Err(error) => return Err(error.into()),
                        Ok(_) => {}
                    }
                    anyhow::ensure!(
                        tokio::time::Instant::now() < deadline,
                        "universe {id} is still deleting; timed out waiting for completion"
                    );
                    tokio::time::sleep_until(
                        deadline
                            .min(tokio::time::Instant::now() + std::time::Duration::from_secs(1)),
                    )
                    .await;
                }
            }
            crate::output::show(args.json, &response)?;
        }
        UniverseCommand::List {
            deleted: false,
            metadata,
        } => {
            let response: api::DeploymentUniverseListResponse = client
                .request(
                    api::METHOD_DEPLOYMENT_UNIVERSES_LIST,
                    api::DeploymentUniverseListParams {
                        metadata: metadata.into_iter().collect(),
                    },
                )
                .await?;
            // The selection may be a handle; the listing gives its UUID.
            let selected = active.active_universe();
            let is_active = |universe: &api::DeploymentUniverseView| {
                selected.as_deref() == Some(universe.universe_id.as_str())
                    || selected.as_deref() == Some(universe.handle.as_str())
            };
            let active_id = response
                .universes
                .iter()
                .find(|universe| is_active(universe))
                .map(|universe| universe.universe_id.clone())
                .or_else(|| {
                    selected
                        .clone()
                        .filter(|s| uuid::Uuid::parse_str(s).is_ok())
                });
            if args.json {
                #[derive(serde::Serialize)]
                struct ListedUniverse {
                    #[serde(flatten)]
                    universe: api::DeploymentUniverseView,
                    active: bool,
                }
                let universes: Vec<_> = response
                    .universes
                    .into_iter()
                    .map(|universe| ListedUniverse {
                        active: is_active(&universe),
                        universe,
                    })
                    .collect();
                print_json(
                    &serde_json::json!({ "universes": universes, "activeUniverseId": active_id }),
                )?;
            } else {
                if response.universes.is_empty() {
                    println!("No universes found.");
                } else {
                    println!("  UUID                                  HANDLE  PROTECTED  EXPIRES");
                }
                for u in response.universes {
                    println!(
                        "{} {}  {}{}  {}  {}",
                        if is_active(&u) { "*" } else { " " },
                        u.universe_id,
                        u.handle,
                        if u.deletion.is_some() {
                            "  (deleting)"
                        } else {
                            ""
                        },
                        u.configuration.protected.unwrap_or(false),
                        u.expires_at_ms
                            .map_or_else(|| "never".into(), |time| time.to_string())
                    );
                }
            }
        }
        UniverseCommand::Create {
            id,
            handle,
            expires_in,
            metadata,
            protected,
            name,
            vaults,
            owner,
        } => {
            let id = id.unwrap_or_else(uuid::Uuid::new_v4).to_string();
            let metadata: std::collections::BTreeMap<_, _> = metadata.into_iter().collect();
            let expires_at_ms = expires_in.map(expiry_after).transpose()?;
            if active.is_platform() {
                anyhow::ensure!(
                    vaults.is_empty(),
                    "--vault needs a direct runtime connection; through Platform a universe's shared vaults follow the vault rules"
                );
                let mut params = serde_json::json!({"organizationId":crate::platform_cli::selected_organization()?,"universeId":id,"name":name.or_else(|| handle.clone()).unwrap_or_else(|| id.clone()),"metadata":metadata});
                if let Some(handle) = handle {
                    params["handle"] = serde_json::json!(handle);
                }
                if let Some(protected) = protected {
                    params["protected"] = serde_json::json!(protected);
                }
                if let Some(expiry) = expires_at_ms {
                    params["expiresAtMs"] = serde_json::json!(expiry);
                }
                if let Some(owner) = owner.value() {
                    params["initialOwner"] = owner;
                }
                let response = client
                    .call_platform("platform/universes/create", params)
                    .await?;
                crate::output::show(args.json, &response)?;
                return Ok(());
            }
            anyhow::ensure!(
                owner.value().is_none() && name.is_none(),
                "name and initial Owner apply only to Platform universe creation"
            );
            let response: api::DeploymentUniverseCreateResponse = client
                .request(
                    api::METHOD_DEPLOYMENT_UNIVERSES_CREATE,
                    api::DeploymentUniverseCreateParams {
                        universe_id: id,
                        handle,
                        metadata,
                        protected: protected.unwrap_or(false),
                        expires_at_ms,
                        vaults,
                    },
                )
                .await?;
            if args.json {
                print_json(&response)?;
            } else {
                println!(
                    "{}  {}",
                    response.universe.universe_id, response.universe.handle
                );
            }
        }
        UniverseCommand::Archive { ref target } | UniverseCommand::Restore { ref target } => {
            anyhow::ensure!(
                active.is_platform(),
                "archive and restore require a Platform connection"
            );
            let response = client.call_platform("platform/universes/update", serde_json::json!({"universe":target,"status":if matches!(args.command, UniverseCommand::Archive { .. }) { "archived" } else { "active" }})).await?;
            crate::output::show(args.json, &response)?;
        }
        UniverseCommand::Protect { target } => {
            let response: api::DeploymentUniverseReadResponse = client
                .request(
                    api::METHOD_DEPLOYMENT_UNIVERSES_CONFIGURATION_PUT,
                    api::DeploymentUniverseConfigurationPutParams {
                        universe: target,
                        configuration: api::UniverseConfiguration {
                            protected: Some(true),
                            ..Default::default()
                        },
                    },
                )
                .await?;
            crate::output::show(args.json, &response.universe)?;
        }
        UniverseCommand::Unprotect { target } => {
            let response: api::DeploymentUniverseReadResponse = client
                .request(
                    api::METHOD_DEPLOYMENT_UNIVERSES_CONFIGURATION_PUT,
                    api::DeploymentUniverseConfigurationPutParams {
                        universe: target,
                        configuration: api::UniverseConfiguration {
                            protected: Some(false),
                            ..Default::default()
                        },
                    },
                )
                .await?;
            crate::output::show(args.json, &response.universe)?;
        }
        UniverseCommand::SetExpiry { target, duration } => {
            let expires_at_ms = if duration == "never" {
                None
            } else {
                Some(expiry_after(
                    crate::session_cli::parse_duration_ms(&duration).map_err(anyhow::Error::msg)?,
                )?)
            };
            let response: api::DeploymentUniverseReadResponse = client
                .request(
                    api::METHOD_DEPLOYMENT_UNIVERSES_EXPIRY_PUT,
                    api::DeploymentUniverseExpiryPutParams {
                        universe: target,
                        expires_at_ms,
                    },
                )
                .await?;
            crate::output::show(args.json, &response.universe)?;
        }
        UniverseCommand::Metadata {
            command: UniverseMetadataCommand::Put { target, metadata },
        } => {
            let response: api::DeploymentUniverseReadResponse = client
                .request(
                    api::METHOD_DEPLOYMENT_UNIVERSES_CONFIGURATION_PUT,
                    api::DeploymentUniverseConfigurationPutParams {
                        universe: target,
                        configuration: api::UniverseConfiguration {
                            metadata: Some(metadata.into_iter().collect()),
                            ..Default::default()
                        },
                    },
                )
                .await?;
            crate::output::show(args.json, &response.universe)?;
        }
        UniverseCommand::SetHandle { target, handle } => {
            let response: api::DeploymentUniverseReadResponse = client
                .request(
                    api::METHOD_DEPLOYMENT_UNIVERSES_HANDLE_PUT,
                    api::DeploymentUniverseHandlePutParams {
                        universe: target,
                        handle,
                    },
                )
                .await?;
            if args.json {
                print_json(&response)?;
            } else {
                println!(
                    "{}  {}",
                    response.universe.universe_id, response.universe.handle
                );
            }
        }
        UniverseCommand::Vaults { command } => {
            let response: api::UniverseVaultListResponse = match command {
                // A universe read: whoever may read the universe may read
                // its list.
                UniverseVaultsCommand::Read { target } => {
                    let connection = crate::connection::ResolvedConnection {
                        universe: Some(target),
                        ..active.clone()
                    };
                    HttpAgentApi::with_connection(connection)
                        .request(api::METHOD_VAULTS_LIST, api::UniverseVaultListParams {})
                        .await?
                }
                UniverseVaultsCommand::Set { target, vaults } => {
                    anyhow::ensure!(
                        !active.is_platform(),
                        "through Platform a universe's shared vaults follow the vault rules; choose its offered vaults with `vaults` in a universe document, or in the universe's settings"
                    );
                    client
                        .request(
                            api::METHOD_DEPLOYMENT_UNIVERSES_VAULTS_PUT,
                            api::DeploymentUniverseVaultsPutParams {
                                universe: target,
                                vaults,
                            },
                        )
                        .await?
                }
            };
            if args.json {
                print_json(&response)?;
            } else {
                let rows: Vec<_> = response.vaults.iter().map(universe_vault_row).collect();
                crate::output::table(
                    &rows,
                    &[("position", "#"), ("vault", "VAULT"), ("vaultId", "UUID")],
                    "No vaults.",
                )?;
            }
        }
        UniverseCommand::Read { target } => {
            let response: api::DeploymentUniverseReadResponse = client
                .request(
                    api::METHOD_DEPLOYMENT_UNIVERSES_READ,
                    api::DeploymentUniverseReadParams { universe: target },
                )
                .await?;
            crate::output::show(args.json, &response.universe)?;
        }
    }
    Ok(())
}

/// One vault of a universe's list as a table row: a shared vault by its
/// handle, the universe's own vault as `(own)`.
fn universe_vault_row(vault: &api::UniverseVaultView) -> serde_json::Value {
    serde_json::json!({
        "position": vault.position,
        "vault": if vault.own {
            "(own)".to_owned()
        } else {
            vault.handle.clone().unwrap_or_default()
        },
        "vaultId": vault.vault_id,
    })
}

#[derive(Debug, Args)]
pub struct TokenArgs {
    #[command(subcommand)]
    command: TokenCommand,
}

#[derive(Debug, Subcommand)]
enum TokenCommand {
    /// Generate a runtime token offline. Configure it on the runtime before use.
    GenerateSecret,
}

pub fn token(_args: TokenArgs) -> Result<()> {
    crate::key_secrets::print_generated_secret(crate::key_secrets::SecretKind::RuntimeToken)
}

#[derive(Debug, Args)]
pub struct ModelsArgs {
    #[command(subcommand)]
    command: ModelsCommand,
}
#[derive(Debug, Subcommand)]
enum ModelsCommand {
    /// Inspect, set, or clear universe model defaults.
    Defaults(crate::model_defaults_cli::ModelDefaultsArgs),
    /// Configure provider endpoints and their API-key or OAuth credentials.
    #[command(visible_alias = "providers")]
    Provider(crate::credentials_cli::CredentialModelArgs),
    /// List the models the universe's providers offer.
    List {
        #[arg(long)]
        json: bool,
        #[arg(long)]
        all: bool,
    },
}
pub async fn models(args: ModelsArgs) -> Result<()> {
    let (json, all) = match args.command {
        ModelsCommand::Defaults(args) => return crate::model_defaults_cli::run(args).await,
        ModelsCommand::Provider(args) => return crate::credentials_cli::model(args).await,
        ModelsCommand::List { json, all } => (json, all),
    };
    let response = HttpAgentApi::from_active()
        .list_models(api::ModelListParams {
            selectable_only: !all,
        })
        .await?;
    if json {
        print_json(&response)?;
    } else {
        crate::output::table(
            &response.models,
            &[
                ("providerId", "PROVIDER"),
                ("apiKind", "API"),
                ("model", "MODEL"),
            ],
            "No models available. Configure a connection with model provider put.",
        )?;
        for provider in &response.providers {
            if let Some(error) = &provider.error {
                eprintln!("{}: {error}", provider.provider_id);
            }
        }
    }
    Ok(())
}
fn print_json(value: &impl serde::Serialize) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct CommandLine {
        #[command(flatten)]
        universe: UniverseArgs,
    }

    #[test]
    fn universe_delete_wait_has_a_default_and_accepts_duration() {
        let args =
            CommandLine::try_parse_from(["universe", "delete", "demo", "--wait", "--yes"]).unwrap();
        assert!(matches!(
            args.universe.command,
            UniverseCommand::Delete {
                wait: Some(300_000),
                yes: true,
                ..
            }
        ));
        let args =
            CommandLine::try_parse_from(["universe", "delete", "demo", "--wait", "2m"]).unwrap();
        assert!(matches!(
            args.universe.command,
            UniverseCommand::Delete {
                wait: Some(120_000),
                yes: false,
                ..
            }
        ));
        assert!(
            CommandLine::try_parse_from(["universe", "delete", "demo", "--wait", "0"]).is_err()
        );
    }

    #[test]
    fn universe_vaults_are_read_and_set_in_order() {
        let args = CommandLine::try_parse_from(["universe", "vaults", "set", "research", "b", "a"])
            .unwrap();
        let UniverseCommand::Vaults {
            command: UniverseVaultsCommand::Set { target, vaults },
        } = args.universe.command
        else {
            panic!("expected vaults set");
        };
        assert_eq!(target, "research");
        assert_eq!(vaults, ["b", "a"]);
        // No vaults detaches every shared vault.
        let args = CommandLine::try_parse_from(["universe", "vaults", "set", "research"]).unwrap();
        assert!(matches!(
            args.universe.command,
            UniverseCommand::Vaults {
                command: UniverseVaultsCommand::Set { ref vaults, .. }
            } if vaults.is_empty()
        ));
        let args =
            CommandLine::try_parse_from(["universe", "create", "--vault", "b", "--vault", "a"])
                .unwrap();
        assert!(matches!(
            args.universe.command,
            UniverseCommand::Create { ref vaults, .. } if vaults == &["b", "a"]
        ));
    }

    #[test]
    fn a_universe_vault_row_names_the_own_vault_and_shared_handles() {
        let own = api::UniverseVaultView {
            vault_id: "u-1".into(),
            position: 0,
            own: true,
            handle: None,
            display_name: None,
            credentials: Vec::new(),
            providers: Vec::new(),
        };
        let shared = api::UniverseVaultView {
            vault_id: "v-1".into(),
            position: 1,
            own: false,
            handle: Some("research-shared".into()),
            display_name: None,
            credentials: Vec::new(),
            providers: Vec::new(),
        };
        assert_eq!(universe_vault_row(&own)["vault"], "(own)");
        assert_eq!(universe_vault_row(&shared)["vault"], "research-shared");
        assert_eq!(universe_vault_row(&shared)["position"], 1);
    }

    #[test]
    fn universe_list_selects_deleted_inventory() {
        let args = CommandLine::try_parse_from(["universe", "list", "--deleted"]).unwrap();
        assert!(matches!(
            args.universe.command,
            UniverseCommand::List { deleted: true, .. }
        ));
    }
}
