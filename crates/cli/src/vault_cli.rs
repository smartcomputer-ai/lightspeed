//! `lightspeed vault …`: shared vaults of credentials and model providers.
//!
//! A shared vault stands alone under a deployment-unique handle and is given
//! to universes through their vault lists: over a direct runtime connection
//! with `lightspeed universe vaults`, and through Platform by the vault's
//! rules (`appliesTo` in a vault document) and each universe's choices. Its
//! contents are managed with the credential and model provider commands and
//! `--vault HANDLE`; through Platform, by a Platform Admin. Every universe also has its own vault, which these
//! commands never list: its contents are the universe's credentials.

use std::collections::BTreeMap;

use anyhow::{Context, Result};
use clap::{Args, Subcommand};

use crate::{administration_cli::parse_metadata_pair, api_client::HttpAgentApi};

#[derive(Debug, Args)]
pub(crate) struct VaultArgs {
    /// Emit results as JSON.
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: VaultCommand,
}

#[derive(Debug, Subcommand)]
enum VaultCommand {
    /// Create a shared vault. Repeating it with the same handle returns the
    /// existing vault unchanged.
    Create {
        /// The vault's deployment-unique handle: lowercase letters, digits
        /// and hyphens.
        handle: String,
        /// UUID for the vault; allocated when omitted.
        #[arg(long)]
        id: Option<uuid::Uuid>,
        #[arg(long = "display-name")]
        display_name: Option<String>,
        /// Descriptive metadata as KEY=VALUE. Repeat for several.
        #[arg(long, value_parser = parse_metadata_pair)]
        metadata: Vec<(String, String)>,
    },
    /// List shared vaults, with how many universes use each.
    List {
        /// Only vaults with this KEY=VALUE metadata entry. Repeat for several.
        #[arg(long, value_parser = parse_metadata_pair)]
        metadata: Vec<(String, String)>,
    },
    /// Read a shared vault by handle or UUID.
    Read { vault: String },
    /// Change a shared vault's handle, display name or metadata. Options left
    /// out keep their values.
    Put {
        vault: String,
        /// A new handle. Requests that use the previous handle stop reaching
        /// the vault.
        #[arg(long)]
        handle: Option<String>,
        #[arg(long = "display-name")]
        display_name: Option<String>,
        /// Replace the metadata with these KEY=VALUE entries. Repeat for
        /// several.
        #[arg(long, value_parser = parse_metadata_pair, conflicts_with = "clear_metadata")]
        metadata: Vec<(String, String)>,
        /// Remove every metadata entry.
        #[arg(long = "clear-metadata")]
        clear_metadata: bool,
    },
    /// Delete a shared vault with every credential and provider in it.
    /// Refused while a universe uses it.
    Delete {
        vault: String,
        /// Skip typing the vault handle to confirm deletion.
        #[arg(long)]
        yes: bool,
    },
}

impl VaultCommand {
    /// The metadata a `put` replaces the stored map with, or `None` to keep it.
    fn replacement_metadata(
        metadata: Vec<(String, String)>,
        clear: bool,
    ) -> Option<BTreeMap<String, String>> {
        (clear || !metadata.is_empty()).then(|| metadata.into_iter().collect())
    }
}

pub(crate) async fn handle(args: VaultArgs) -> Result<()> {
    // Through Platform the Platform decides: it admits a Platform Admin.
    let client = HttpAgentApi::from_active();
    match args.command {
        VaultCommand::Create {
            handle,
            id,
            display_name,
            metadata,
        } => {
            let response: api::DeploymentVaultCreateResponse = client
                .request(
                    api::METHOD_DEPLOYMENT_VAULTS_CREATE,
                    api::DeploymentVaultCreateParams {
                        vault_id: id.map(|id| id.to_string()),
                        handle,
                        display_name,
                        metadata: metadata.into_iter().collect(),
                    },
                )
                .await?;
            if args.json {
                return crate::output::show(true, &response);
            }
            if !response.created {
                println!("A vault with this handle exists; it is unchanged.");
            }
            crate::output::show(false, &response.vault)
        }
        VaultCommand::List { metadata } => {
            let response: api::DeploymentVaultListResponse = client
                .request(
                    api::METHOD_DEPLOYMENT_VAULTS_LIST,
                    api::DeploymentVaultListParams {
                        metadata: metadata.into_iter().collect(),
                    },
                )
                .await?;
            if args.json {
                return crate::output::show(true, &response);
            }
            crate::output::table(
                &response.vaults,
                &[
                    ("handle", "HANDLE"),
                    ("displayName", "NAME"),
                    ("universes", "UNIVERSES"),
                    ("vaultId", "UUID"),
                ],
                "No shared vaults.",
            )
        }
        VaultCommand::Read { vault } => {
            let response = read(&client, vault).await?;
            crate::output::show(args.json, &response.vault)
        }
        VaultCommand::Put {
            vault,
            handle,
            display_name,
            metadata,
            clear_metadata,
        } => {
            let response: api::DeploymentVaultReadResponse = client
                .request(
                    api::METHOD_DEPLOYMENT_VAULTS_PUT,
                    api::DeploymentVaultPutParams {
                        vault,
                        handle,
                        display_name,
                        metadata: VaultCommand::replacement_metadata(metadata, clear_metadata),
                    },
                )
                .await?;
            crate::output::show(args.json, &response.vault)
        }
        VaultCommand::Delete { vault, yes } => {
            let current = read(&client, vault).await?.vault;
            if !yes {
                use std::io::{IsTerminal as _, Write as _};
                anyhow::ensure!(
                    std::io::stdin().is_terminal(),
                    "vault deletion requires --yes when stdin is not a terminal"
                );
                eprint!(
                    "Type {} to permanently delete this vault and every credential in it: ",
                    current.handle
                );
                std::io::stderr().flush()?;
                let mut confirmation = String::new();
                std::io::stdin().read_line(&mut confirmation)?;
                anyhow::ensure!(
                    confirmation.trim() == current.handle,
                    "vault deletion cancelled: handle did not match"
                );
            }
            let response: api::DeploymentVaultDeleteResponse = client
                .request(
                    api::METHOD_DEPLOYMENT_VAULTS_DELETE,
                    api::DeploymentVaultDeleteParams {
                        vault: current.vault_id,
                    },
                )
                .await?;
            if args.json {
                return crate::output::show(true, &response);
            }
            if response.deleted {
                println!("Deleted vault {}.", current.handle);
            } else {
                println!("Vault {} was already deleted.", current.handle);
            }
            Ok(())
        }
    }
}

async fn read(client: &HttpAgentApi, vault: String) -> Result<api::DeploymentVaultReadResponse> {
    client
        .request(
            api::METHOD_DEPLOYMENT_VAULTS_READ,
            api::DeploymentVaultReadParams {
                vault: vault.clone(),
            },
        )
        .await
        .with_context(|| format!("read vault {vault}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct CommandLine {
        #[command(flatten)]
        vault: VaultArgs,
    }

    #[test]
    fn create_takes_a_handle_and_optional_settings() {
        let args = CommandLine::try_parse_from([
            "vault",
            "create",
            "research-shared",
            "--display-name",
            "Research",
            "--metadata",
            "team=research",
        ])
        .unwrap();
        let VaultCommand::Create {
            handle,
            id,
            display_name,
            metadata,
        } = args.vault.command
        else {
            panic!("expected create");
        };
        assert_eq!(handle, "research-shared");
        assert_eq!(id, None);
        assert_eq!(display_name.as_deref(), Some("Research"));
        assert_eq!(metadata, [("team".to_owned(), "research".to_owned())]);
        assert!(CommandLine::try_parse_from(["vault", "create"]).is_err());
    }

    #[test]
    fn put_keeps_metadata_unless_it_is_given_or_cleared() {
        let metadata = |argv: &[&str]| {
            let args = CommandLine::try_parse_from(argv).unwrap();
            let VaultCommand::Put {
                metadata,
                clear_metadata,
                ..
            } = args.vault.command
            else {
                panic!("expected put");
            };
            VaultCommand::replacement_metadata(metadata, clear_metadata)
        };
        assert_eq!(metadata(&["vault", "put", "shared"]), None);
        assert_eq!(
            metadata(&["vault", "put", "shared", "--clear-metadata"]),
            Some(BTreeMap::new())
        );
        assert_eq!(
            metadata(&["vault", "put", "shared", "--metadata", "a=b"]),
            Some(BTreeMap::from([("a".to_owned(), "b".to_owned())]))
        );
        assert!(
            CommandLine::try_parse_from([
                "vault",
                "put",
                "shared",
                "--metadata",
                "a=b",
                "--clear-metadata"
            ])
            .is_err()
        );
    }

    #[test]
    fn delete_names_the_vault_and_may_skip_confirmation() {
        let args = CommandLine::try_parse_from(["vault", "delete", "shared", "--yes"]).unwrap();
        assert!(matches!(
            args.vault.command,
            VaultCommand::Delete { ref vault, yes: true } if vault == "shared"
        ));
    }
}
