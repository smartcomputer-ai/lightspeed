//! Environment lifecycle management, connectivity, runtime resolution, and source discovery.
use api::*;
use lifecycle::parse_registry_environment_id;
use provider_controllers::ProviderControllerConnector;
use providers::map_environments_error;
use signals::EnvironmentSignals;
use std::{collections::BTreeMap, sync::Arc};
use store_pg::PgStore;
pub mod fake_controller;
pub(crate) mod lifecycle;
pub(crate) mod network;
pub(crate) mod provider_controllers;
pub(crate) mod providers;
pub(crate) mod registration;
pub mod signals;

pub(crate) mod connections;
pub mod gateway;
pub(crate) mod prompts;
pub(crate) mod resolver;
pub mod runtime;
pub(crate) mod skills;
pub(crate) mod sources;
pub(crate) mod variable_sources;
pub(crate) mod variables;
pub(crate) mod workspaces;

pub use workspaces::runner::run_workspace_syncs;

/// External sessions currently speak ACP to the environment agent.
pub(crate) const ACP_DRIVER: &str = "acp";

/// Whether the directory that an external session opened in can be the one that a retry of
/// its start asks for. Only the machine knows what a relative one is relative to, but it has to
/// be the end of the path.
pub(crate) fn may_be_directory(requested: Option<&str>, opened: Option<&str>) -> bool {
    requested.is_none_or(|requested| {
        if environment_protocol::paths::EnvironmentPath::new(requested).is_ok() {
            return Some(requested) == opened;
        }
        let parts = |path: &str| -> Vec<String> {
            path.split(['/', '\\'])
                .filter(|part| !matches!(*part, "" | "."))
                .map(str::to_owned)
                .collect()
        };
        let requested = parts(requested);
        requested.iter().any(|part| part == "..")
            || opened.is_some_and(|opened| parts(opened).ends_with(&requested))
    })
}

#[derive(Clone)]
pub(crate) struct EnvironmentService {
    pub(crate) store: Arc<PgStore>,
    /// The vaults that the secrets of variables are in.
    pub(crate) vaults: Arc<dyn crate::credential_vaults::VaultDirectory>,
    pub(crate) provider_controller_connector: Arc<dyn ProviderControllerConnector>,
    pub(crate) signals: Arc<EnvironmentSignals>,
}
fn now_ms() -> Result<i64, AgentApiError> {
    i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|e| AgentApiError::internal(e.to_string()))?
            .as_millis(),
    )
    .map_err(|e| AgentApiError::internal(e.to_string()))
}

fn validate_caller_metadata(metadata: &BTreeMap<String, String>) -> Result<(), AgentApiError> {
    environment_protocol::metadata::validate_caller_metadata(metadata)
        .map_err(|error| AgentApiError::invalid_request(format!("invalid metadata: {error}")))
}

/// A description as people type it: trimmed, and none when nothing is left.
fn clean_description(description: Option<String>) -> Option<String> {
    description
        .map(|description| description.trim().to_owned())
        .filter(|description| !description.is_empty())
}

#[cfg(test)]
mod tests {
    use super::may_be_directory;

    #[test]
    fn a_retry_names_the_directory_that_was_opened() {
        let opened = Some("/home/agent/app");
        for requested in [
            "app",
            "./app/",
            "agent/app",
            "../agent/app",
            ".",
            "/home/agent/app",
        ] {
            assert!(may_be_directory(Some(requested), opened), "{requested:?}");
        }
        assert!(may_be_directory(None, opened));
        for requested in ["other", "pp", "app/src", "/home/agent", "C:/app"] {
            assert!(!may_be_directory(Some(requested), opened), "{requested:?}");
        }
        assert!(may_be_directory(Some("src\\app"), Some("C:/src/app")));
    }
}
