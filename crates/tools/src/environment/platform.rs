//! Model context describing the selected remote environment.
use environment_protocol::data::handshake::InitializeResponse;
use harness::{
    BlobRef, ContextEntryInput,
    storage::{BlobStore, BlobStoreError},
};

pub const CONTEXT_KEY: &str = "runtime.catalog.active_environment";

pub async fn catalog_entry(
    blobs: &dyn BlobStore,
    id: &str,
    facts: &InitializeResponse,
    origin: String,
) -> Result<ContextEntryInput, BlobStoreError> {
    let body = describe(id, facts);
    // The rendered observation is also its source. Handshake-only facts and list ordering
    // must not create a new provenance reference for the same catalog.
    let observation = BlobRef::from_bytes(body.as_bytes());
    let mut entry =
        crate::catalog::catalog_context_input(blobs, "Active environment", body, observation)
            .await?;
    entry.origin = Some(origin);
    Ok(entry)
}

pub fn describe(id: &str, facts: &InitializeResponse) -> String {
    let platform = &facts.platform;
    let mut text = format!(
        "Active environment: {id}\nPlatform and capabilities last reported by the daemon. Use environment_read for current status and working directory.\nOperating system: {:?}\n",
        platform.os,
    );
    if let Some(home) = &facts.home_directory {
        text.push_str(&format!("Execution user home: {}\n", home.to_native()));
    }
    if let Some(default) = platform.default_shell {
        text.push_str(&format!("Default shell: {}\n", shell_name(default)));
    } else {
        text.push_str("No default shell is available. Use direct program argv or explicitly select an available shell.\n");
    }
    let mut shells: Vec<_> = platform.shells.iter().collect();
    shells.sort_by_key(|shell| shell_name(shell.kind));
    for shell in shells {
        text.push_str(&format!(
            "Shell {}: {} (version {})\n",
            shell_name(shell.kind),
            shell.executable.to_native(),
            shell.version
        ));
    }
    text.push_str("Shell commands use these remote facts, regardless of the controller OS. Direct argv commands do not use a shell. Unavailable shells fail without fallback.\n");
    if platform.os == environment_protocol::data::platform::OperatingSystem::Windows {
        if platform.default_shell.is_some() {
            text.push_str("Use PowerShell syntax for the default shell. ");
        }
        text.push_str("Profiles are off unless login is explicitly true. An installed Git Bash requires shell: gitBash. Use native drive paths for file tools; relative paths resolve against the working directory. Prefer structured file tools for edits. Keep destructive shell operations in one shell. Terminal EOF is unavailable.\n");
    }
    if let Some(process) = &facts.capabilities.process {
        text.push_str(&format!(
            "Process support: terminal={}, pipe interrupt={}, terminal interrupt={}.\n",
            process.pty, process.interrupt.pipe, process.interrupt.pty
        ));
        if process.termination
            == environment_protocol::data::platform::TerminationMode::ImmediateKill
        {
            text.push_str("Terminate or kill stops the owned process tree immediately.\n");
        }
    } else {
        text.push_str("Process execution is unavailable.\n");
    }
    text.push_str(if facts.capabilities.job.is_some() {
        "Durable jobs are available and accept direct program argv.\n"
    } else {
        "Durable jobs are unavailable.\n"
    });
    if let Some(catalog) = &facts.capabilities.agent
        && !catalog.agents.is_empty()
    {
        text.push_str("Configured agents on this environment\n");
        let mut agents: Vec<_> = catalog.agents.iter().collect();
        agents.sort_by_key(|agent| &agent.agent_id);
        for agent in agents {
            text.push_str(&format!(
                "- {} (id {}, driver {})\n",
                agent.display_name, agent.agent_id, agent.driver
            ));
        }
    }
    if !facts
        .capabilities
        .filesystem
        .as_ref()
        .is_some_and(|fs| fs.transfer)
    {
        text.push_str("File/tree transfers are unavailable. File read and write tools are separate capabilities.\n");
    }
    text
}

fn shell_name(kind: environment_protocol::data::platform::ShellKind) -> &'static str {
    use environment_protocol::data::platform::ShellKind::*;
    match kind {
        Bash => "bash",
        PowerShell => "powerShell",
        WindowsPowerShell => "windowsPowerShell",
        GitBash => "gitBash",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    #[test]
    fn active_environment_names_its_own_configured_agents() {
        let fixture: Value = serde_json::from_str(include_str!(
            "../../../environment-protocol/fixtures/data/initialize.json"
        ))
        .unwrap();
        let mut facts: InitializeResponse =
            serde_json::from_value(fixture["response"].clone()).unwrap();
        let description = describe("devbox", &facts);
        assert!(description.contains("OpenCode (id opencode, driver acp)"));
        facts.capabilities.agent = None;
        assert!(!describe("devbox", &facts).contains("Configured agents"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn reordered_capabilities_and_a_new_default_cwd_preserve_publication() {
        let mut fixture: Value = serde_json::from_str(include_str!(
            "../../../environment-protocol/fixtures/data/initialize.json"
        ))
        .unwrap();
        let facts = &mut fixture["response"];
        facts["platform"]["shells"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({
                "kind": "powerShell", "executable": "/bin/pwsh", "version": "7"
            }));
        facts["capabilities"]["agent"]["agents"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({
                "agentId": "codex", "displayName": "Codex", "driver": "acp"
            }));
        let blobs = harness::storage::InMemoryBlobStore::new();
        let publish = async |facts: &Value| {
            let handshake = serde_json::from_value(facts.clone()).unwrap();
            catalog_entry(&blobs, "devbox", &handshake, "devbox-scope".into())
                .await
                .unwrap()
        };
        let first = publish(facts).await;
        facts["platform"]["shells"]
            .as_array_mut()
            .unwrap()
            .reverse();
        facts["capabilities"]["agent"]["agents"]
            .as_array_mut()
            .unwrap()
            .reverse();
        facts["defaultCwd"] = serde_json::json!("/new-cwd");
        let reordered = publish(facts).await;
        assert_eq!(reordered, first);
        assert!(
            crate::catalog::catalog_publication_command(Some(&first), CONTEXT_KEY, reordered)
                .is_none()
        );
        facts["capabilities"]["agent"]["agents"]
            .as_array_mut()
            .unwrap()
            .clear();
        let changed = publish(facts).await;
        assert!(
            crate::catalog::catalog_publication_command(Some(&first), CONTEXT_KEY, changed)
                .is_some()
        );
    }
}
