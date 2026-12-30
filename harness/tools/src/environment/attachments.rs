//! The environment catalog: the session's machine as the model sees it, with what
//! the session may do there. Built from the configuration and the registry record,
//! never from a live machine, and published like the sub-agent catalog.
//!
//! When the session has moved to another machine, the catalog says so, because the
//! conversation still has the paths of the former one.
//!
//! A machine that a session may run commands on also lists its variables:
//! names, descriptions and which ones are secret, never a value. Whether one
//! can be delivered right now is left out. That changes on its own, and every
//! change of a catalog costs the prompt cache; the result of a command says
//! it instead.
//!
//! Workspaces that are folders on the machine are listed in the same way, with
//! their path and whether they may be changed.

use environment_protocol::paths::EnvironmentPath;
use harness::storage::{BlobStore, BlobStoreError};
use harness::{
    BlobRef, ContextEntryInput, CoreAgentCommand, EnvironmentAccess, SessionEnvironment,
};
use serde::{Deserialize, Serialize};

use crate::catalog::{
    ENVIRONMENT_CATALOG_CONTEXT_KEY, catalog_context_input, catalog_publication_command,
};
use crate::environment::control::ENVIRONMENT_READ_TOOL_NAME;
use crate::untrusted::{MAX_NAME_CHARS, quoted};

pub const ENVIRONMENT_CATALOG_SCHEMA_VERSION: &str = "lightspeed.environments.catalog.v2";

/// Most variables the catalog names per environment. A command can list the
/// others.
const MAX_LISTED_VARIABLES: usize = 100;
/// Most bytes the listed variables of one environment take, descriptions
/// included.
const MAX_LISTED_VARIABLES_BYTES: usize = 16 * 1024;
/// Most characters of the session's directory.
const MAX_DIRECTORY_CHARS: usize = 1_000;
/// Most characters of a workspace's description.
const MAX_WORKSPACE_DESCRIPTION: usize = 500;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvironmentCatalogSnapshot {
    pub schema_version: String,
    pub environment: EnvironmentCatalogEntry,
    /// The machine that the session worked on before. It stays here while the session
    /// does not move again, so that the catalog does not change on its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub moved_from: Option<FormerEnvironment>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FormerEnvironment {
    #[serde(skip)]
    pub handle: Option<String>,
    pub environment_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvironmentCatalogEntry {
    #[serde(skip)]
    pub handle: Option<String>,
    pub environment_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    pub access: EnvironmentAccess,
    /// Where commands start, as the session has it: absolute, or below the root
    /// directory of the machine. Absent is the root directory itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub directory: Option<String>,
    /// What commands get, in name order. Empty when the session may not run any.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub variables: Vec<EnvironmentCatalogVariable>,
    /// The folders of connected workspaces, in the order of their paths.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub workspaces: Vec<EnvironmentCatalogWorkspace>,
}

/// A folder on the machine that is kept the same as a workspace.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvironmentCatalogWorkspace {
    /// Absolute, or below the root directory of the machine as long as no sync has found
    /// the folder yet.
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Changes there also go to the workspace. Otherwise they are undone.
    pub editable: bool,
}

/// A variable of an environment as the model sees it. It has no field for
/// the value.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvironmentCatalogVariable {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub secret: bool,
    /// The variable holds the path of a file with the content.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub file: bool,
}

/// What the registry knows about the machine.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EnvironmentCatalogRecord {
    pub display_name: Option<String>,
    pub variables: Vec<EnvironmentCatalogVariable>,
    pub workspaces: Vec<EnvironmentCatalogWorkspace>,
}

impl EnvironmentCatalogSnapshot {
    /// `previous` is the catalog that the model has now, see [`published_environment_catalog`].
    pub fn new(
        environment: &SessionEnvironment,
        access: EnvironmentAccess,
        mut record: EnvironmentCatalogRecord,
        previous: Option<&EnvironmentCatalogSnapshot>,
    ) -> Self {
        if !access.allows_exec() {
            record.variables.clear();
        }
        record
            .variables
            .sort_by(|left, right| left.name.cmp(&right.name));
        record
            .workspaces
            .sort_by(|left, right| left.path.cmp(&right.path));
        let moved_from = previous.and_then(|previous| {
            if previous.environment.environment_id == environment.environment_id {
                previous.moved_from.clone()
            } else {
                Some(FormerEnvironment {
                    handle: None,
                    environment_id: previous.environment.environment_id.clone(),
                    display_name: previous.environment.display_name.clone(),
                })
            }
        });
        Self {
            schema_version: ENVIRONMENT_CATALOG_SCHEMA_VERSION.to_owned(),
            environment: EnvironmentCatalogEntry {
                handle: None,
                environment_id: environment.environment_id.clone(),
                display_name: record.display_name,
                access,
                directory: environment.directory.clone(),
                variables: record.variables,
                workspaces: record.workspaces,
            },
            moved_from,
        }
    }
}

fn named(environment_id: &str, handle: Option<&str>, display_name: Option<&str>) -> String {
    let name = display_name
        .filter(|name| !name.trim().is_empty() && *name != environment_id)
        .map(|name| format!(" ({name})"))
        .unwrap_or_default();
    format!("{}{name}", handle.unwrap_or(environment_id))
}

pub(crate) fn environment_catalog_text(catalog: &EnvironmentCatalogSnapshot) -> String {
    let entry = &catalog.environment;
    let mut text = String::new();
    if let Some(former) = &catalog.moved_from {
        text.push_str(&format!(
            "This session has moved here from {}. Paths and files that came up before are on that machine, not on this one. Commands that still run there report their results as usual.\n\n",
            named(&former.environment_id, former.handle.as_deref(), former.display_name.as_deref())
        ));
    }
    text.push_str(&format!(
        "The machine of this session. File tools and commands work on it.\n\n- {}\n  access: {}\n",
        named(
            &entry.environment_id,
            entry.handle.as_deref(),
            entry.display_name.as_deref()
        ),
        entry.access.describe()
    ));
    if let Some(directory) = &entry.directory {
        text.push_str(&format!(
            "  directory: {}\n",
            quoted(directory, MAX_DIRECTORY_CHARS)
        ));
    }
    push_variables(&mut text, &entry.variables);
    push_workspaces(&mut text, &entry.workspaces);
    if !entry.variables.is_empty() {
        text.push_str(
            "\nEvery command gets the variables. The values of secret ones are masked in the output. If a command starts without one of them, its result says so.\n",
        );
    }
    if !entry.workspaces.is_empty() {
        text.push_str(WORKSPACES_EXPLAINED);
    }
    text.push_str(&format!(
        "\n{ENVIRONMENT_READ_TOOL_NAME} has the live status, the platform and the working directory."
    ));
    text
}

const WORKSPACES_EXPLAINED: &str = "\nThe folders of workspaces are ordinary folders that others use too, on other machines or in the web. Changes by others arrive there before each command, so a file may have changed since you read it: edit it in place, and don't write it anew. In an editable one, every change you make is saved for all of them, also a password in a file; in a read-only one, it is undone. Generated files such as node_modules, .git and Python environments, and everything that a .gitignore excludes, stay on the machine and are not saved. Keep databases and other files that a program writes all the time somewhere else. environment_read has the state of these folders, also what was not saved.\n";

fn push_workspaces(text: &mut String, workspaces: &[EnvironmentCatalogWorkspace]) {
    if workspaces.is_empty() {
        return;
    }
    text.push_str("  folders of workspaces:\n");
    for workspace in workspaces {
        let access = if workspace.editable {
            "editable"
        } else {
            "read-only"
        };
        let description = workspace
            .description
            .as_deref()
            .map(|description| description.split_whitespace().collect::<Vec<_>>().join(" "))
            .filter(|description| !description.is_empty())
            .map(|description| format!(": {}", quoted(&description, MAX_WORKSPACE_DESCRIPTION)))
            .unwrap_or_default();
        let path = quoted(&workspace.path, MAX_NAME_CHARS);
        let place = if EnvironmentPath::new(workspace.path.as_str()).is_ok() {
            ""
        } else {
            " below the root directory of the machine"
        };
        text.push_str(&format!("    - {path}{place} ({access}){description}\n"));
    }
}

fn push_variables(text: &mut String, variables: &[EnvironmentCatalogVariable]) {
    if variables.is_empty() {
        return;
    }
    text.push_str("  variables:\n");
    let start = text.len();
    for (index, variable) in variables.iter().enumerate() {
        let line = variable_line(variable);
        if index == MAX_LISTED_VARIABLES
            || text.len() - start + line.len() > MAX_LISTED_VARIABLES_BYTES
        {
            text.push_str(&format!(
                "    and {} more; list their names with a command, for example `env`\n",
                variables.len() - index
            ));
            return;
        }
        text.push_str(&line);
    }
}

fn variable_line(variable: &EnvironmentCatalogVariable) -> String {
    let kind = match (variable.secret, variable.file) {
        (true, true) => " (path of a file with the secret)",
        (true, false) => " (secret)",
        (false, true) => " (path of a file)",
        (false, false) => "",
    };
    let description = variable
        .description
        .as_deref()
        .map(|description| description.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|description| !description.is_empty())
        .map(|description| format!(": {description}"))
        .unwrap_or_default();
    format!("    - {}{kind}{description}\n", variable.name)
}

#[derive(Debug, thiserror::Error)]
pub enum EnvironmentCatalogError {
    #[error(transparent)]
    BlobStore(#[from] BlobStoreError),

    #[error("failed to encode environment catalog: {message}")]
    Encode { message: String },
}

pub async fn environment_catalog_context_input(
    blobs: &dyn BlobStore,
    snapshot: &EnvironmentCatalogSnapshot,
    snapshot_ref: BlobRef,
) -> Result<ContextEntryInput, BlobStoreError> {
    let mut entry = catalog_context_input(
        blobs,
        "Environment catalog",
        environment_catalog_text(snapshot),
        snapshot_ref,
    )
    .await?;
    entry.origin = Some("runtime.environments".to_owned());
    Ok(entry)
}

/// The catalog that `current` was published from. `None` if there is none, or if another
/// version wrote it.
pub async fn published_environment_catalog(
    blobs: &dyn BlobStore,
    current: Option<&ContextEntryInput>,
) -> Result<Option<EnvironmentCatalogSnapshot>, BlobStoreError> {
    let Some(snapshot_ref) = current.and_then(|entry| entry.provenance_ref.as_ref()) else {
        return Ok(None);
    };
    let bytes = blobs.read_bytes(snapshot_ref).await?;
    Ok(serde_json::from_slice(&bytes).ok())
}

/// Write the snapshot to CAS and return the upsert when it differs from the
/// active entry (content-addressed, so an unchanged catalog is a no-op).
pub async fn prepare_environment_catalog_publication(
    blobs: &dyn BlobStore,
    current: Option<&ContextEntryInput>,
    snapshot: &EnvironmentCatalogSnapshot,
) -> Result<Option<CoreAgentCommand>, EnvironmentCatalogError> {
    let bytes = serde_json::to_vec(snapshot).map_err(|error| EnvironmentCatalogError::Encode {
        message: error.to_string(),
    })?;
    let catalog_ref = blobs.put_bytes(bytes).await?;
    let entry = environment_catalog_context_input(blobs, snapshot, catalog_ref).await?;
    Ok(catalog_publication_command(
        current,
        ENVIRONMENT_CATALOG_CONTEXT_KEY,
        entry,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn machine(environment_id: &str) -> SessionEnvironment {
        SessionEnvironment {
            environment_id: environment_id.to_owned(),
            directory: None,
        }
    }

    fn snapshot(
        access: EnvironmentAccess,
        record: EnvironmentCatalogRecord,
    ) -> EnvironmentCatalogSnapshot {
        EnvironmentCatalogSnapshot::new(&machine("env_ci"), access, record, None)
    }

    #[test]
    fn the_text_has_the_machine_its_access_and_its_directory() {
        let record = EnvironmentCatalogRecord {
            display_name: Some("CI runner".to_owned()),
            ..Default::default()
        };
        let text = environment_catalog_text(&snapshot(EnvironmentAccess::Edit, record.clone()));
        assert!(
            text.contains("- env_ci (CI runner)\n  access: read, edit\n\nenvironment_read"),
            "{text}"
        );
        assert!(!text.contains("moved"));
        let environment = SessionEnvironment {
            directory: Some("shop".to_owned()),
            ..machine("env_ci")
        };
        let below =
            EnvironmentCatalogSnapshot::new(&environment, EnvironmentAccess::Edit, record, None);
        assert!(environment_catalog_text(&below).contains("\n  directory: \"shop\"\n"));
    }

    #[test]
    fn a_move_is_told_until_the_next_one() {
        let on = |id: &str, previous| {
            let record = EnvironmentCatalogRecord {
                display_name: Some(format!("The {id}")),
                ..Default::default()
            };
            EnvironmentCatalogSnapshot::new(&machine(id), EnvironmentAccess::Read, record, previous)
        };
        let first = on("old", None);
        assert_eq!(first.moved_from, None);
        let moved = on("new", Some(&first));
        let text = environment_catalog_text(&moved);
        assert!(
            text.starts_with("This session has moved here from old (The old). Paths"),
            "{text}"
        );
        // Another look at the same machine does not change the catalog.
        assert_eq!(on("new", Some(&moved)), moved);
        let again = on("third", Some(&moved));
        assert_eq!(again.moved_from.unwrap().environment_id, "new");
    }

    fn variable(name: &str, description: Option<&str>) -> EnvironmentCatalogVariable {
        EnvironmentCatalogVariable {
            name: name.to_owned(),
            description: description.map(str::to_owned),
            secret: false,
            file: false,
        }
    }

    #[test]
    fn folders_of_workspaces_say_whether_they_may_be_changed() {
        // Also without commands: the file tools reach them.
        let with = snapshot(
            EnvironmentAccess::Read,
            EnvironmentCatalogRecord {
                workspaces: vec![
                    EnvironmentCatalogWorkspace {
                        path: "/home/agent/skills".to_owned(),
                        description: Some("What we learned\nabout the ledger".to_owned()),
                        editable: true,
                    },
                    EnvironmentCatalogWorkspace {
                        path: "/home/agent/rules".to_owned(),
                        description: None,
                        editable: false,
                    },
                    // No sync has found it yet.
                    EnvironmentCatalogWorkspace {
                        path: "notes".to_owned(),
                        description: None,
                        editable: true,
                    },
                ],
                ..Default::default()
            },
        );
        let text = environment_catalog_text(&with);
        assert!(
            text.contains(
                "- env_ci\n  access: read\n  folders of workspaces:\n    \
                 - \"/home/agent/rules\" (read-only)\n    \
                 - \"/home/agent/skills\" (editable): \"What we learned about the ledger\"\n    \
                 - \"notes\" below the root directory of the machine (editable)\n\nThe folders"
            ),
            "{text}"
        );
        let without = snapshot(EnvironmentAccess::Read, Default::default());
        assert!(!environment_catalog_text(&without).contains("workspaces"));
    }

    #[test]
    fn variables_are_named_only_where_commands_may_run() {
        let variables = vec![
            EnvironmentCatalogVariable {
                secret: true,
                ..variable("JIRA_TOKEN", Some("Read-only login\nfor the ledger."))
            },
            variable("AWS_REGION", None),
            EnvironmentCatalogVariable {
                secret: true,
                file: true,
                ..variable("SSH_KEY", Some("Deploy key"))
            },
            EnvironmentCatalogVariable {
                file: true,
                ..variable("TNS_CONFIG", None)
            },
        ];
        for access in [
            EnvironmentAccess::Read,
            EnvironmentAccess::Edit,
            EnvironmentAccess::Exec,
        ] {
            let text = environment_catalog_text(&snapshot(
                access,
                EnvironmentCatalogRecord {
                    variables: variables.clone(),
                    ..Default::default()
                },
            ));
            assert_eq!(
                text.contains(
                    "  variables:\n    \
                     - AWS_REGION\n    \
                     - JIRA_TOKEN (secret): Read-only login for the ledger.\n    \
                     - SSH_KEY (path of a file with the secret): Deploy key\n    \
                     - TNS_CONFIG (path of a file)\n\nEvery command"
                ),
                access.allows_exec(),
                "{text}"
            );
            assert_eq!(text.contains("JIRA_TOKEN"), access.allows_exec());
        }
    }

    #[test]
    fn a_long_list_of_variables_is_cut() {
        let text = |count: usize, description: Option<&str>| {
            environment_catalog_text(&snapshot(
                EnvironmentAccess::Exec,
                EnvironmentCatalogRecord {
                    variables: (0..count)
                        .map(|index| variable(&format!("V_{index:03}"), description))
                        .collect(),
                    ..Default::default()
                },
            ))
        };
        let exact = text(MAX_LISTED_VARIABLES, None);
        assert!(exact.contains("- V_099\n") && !exact.contains(" more;"));
        let more = text(MAX_LISTED_VARIABLES + 20, None);
        assert!(more.contains("- V_099\n") && !more.contains("- V_100\n"));
        assert!(more.contains("and 20 more; list their names with a command"));
        // Long descriptions count as well.
        let long = "d".repeat(1_000);
        let verbose = text(50, Some(&long));
        assert!(verbose.len() < MAX_LISTED_VARIABLES_BYTES + 2_000);
        assert!(verbose.contains("and 34 more;"), "{verbose}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn publication_is_a_no_op_when_unchanged_and_can_be_read_back() {
        let blobs = harness::storage::InMemoryBlobStore::new();
        let snapshot = snapshot(EnvironmentAccess::Read, Default::default());
        let first = prepare_environment_catalog_publication(&blobs, None, &snapshot)
            .await
            .unwrap()
            .expect("first publication upserts");
        let CoreAgentCommand::UpsertContext { mut entry, key, .. } = first else {
            panic!("expected an upsert");
        };
        assert_eq!(key.as_str(), ENVIRONMENT_CATALOG_CONTEXT_KEY);
        assert!(
            prepare_environment_catalog_publication(&blobs, Some(&entry), &snapshot)
                .await
                .unwrap()
                .is_none()
        );
        let read = published_environment_catalog(&blobs, Some(&entry)).await;
        assert_eq!(read.unwrap(), Some(snapshot));
        assert_eq!(
            published_environment_catalog(&blobs, None).await.unwrap(),
            None
        );
        entry.provenance_ref = Some(blobs.put_bytes(b"{}".to_vec()).await.unwrap());
        let other = published_environment_catalog(&blobs, Some(&entry)).await;
        assert_eq!(other.unwrap(), None);
    }
}
