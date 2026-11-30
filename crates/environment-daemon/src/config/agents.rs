//! Launch definitions owned by the environment operator, under envd's private state directory.

use std::{
    collections::BTreeMap,
    fs::File,
    io::ErrorKind,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use environment_protocol::{
    data::{
        agent::{AgentCapabilities, AgentDescriptor, AgentLimits},
        exec::{CommandSpec, ExecInput},
        platform::{ProcessTree, TerminationMode},
    },
    ids::{AgentDriverId, AgentId},
    metadata::DisplayName,
};
use serde::Deserialize;

const MAX_MESSAGE_BYTES: u64 = 8 * 1024 * 1024;
const DEFAULT_JOURNAL_BYTES: u64 = 1024 * 1024 * 1024;
/// A running instance nobody reads or writes is stopped after this. It
/// exceeds the runtime's idle stop, so a live consumer always stops its own
/// idle instance first.
const AGENT_READ_LEASE: Duration = Duration::from_secs(30 * 60);
/// How long a terminal, fully consumed instance keeps its record, journal
/// tail and send receipts, matching the job record retention.
const AGENT_RECORD_RETENTION: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// How long a terminal instance nobody read to its end keeps the same. An
/// abandoned journal may hold `maxUnacknowledgedBytes`, so it cannot stay
/// for good.
const AGENT_UNREAD_RETENTION: Duration = Duration::from_secs(30 * 24 * 60 * 60);

#[derive(Clone)]
pub(crate) struct AgentLaunch {
    pub argv: Vec<String>,
    pub env: BTreeMap<String, String>,
}

pub(crate) struct AgentSettings {
    pub capabilities: AgentCapabilities,
    pub definitions: BTreeMap<AgentId, AgentLaunch>,
    pub limits: AgentLimits,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct LaunchDefinition {
    agent_id: AgentId,
    display_name: DisplayName,
    driver: AgentDriverId,
    argv: Vec<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct LaunchFile {
    agents: Vec<LaunchDefinition>,
    max_message_bytes: Option<u64>,
    max_unacknowledged_bytes: Option<u64>,
}

impl AgentSettings {
    pub fn load(state_dir: &Path) -> Result<Option<Self>> {
        let path = state_dir.join("agents.json");
        let file: LaunchFile = match File::open(&path) {
            Ok(file) => serde_json::from_reader(std::io::BufReader::new(file))
                .with_context(|| format!("decode {}", path.display()))?,
            Err(error) if error.kind() == ErrorKind::NotFound => {
                if !crate::agents::AgentManager::has_records(state_dir)? {
                    return Ok(None);
                }
                // The previous catalog may have been removed; its instances are still readable.
                LaunchFile::default()
            }
            Err(error) => return Err(error).with_context(|| format!("open {}", path.display())),
        };
        Self::from_file(file)
            .with_context(|| format!("configure agents from {}", path.display()))
            .map(Some)
    }

    fn from_file(file: LaunchFile) -> Result<Self> {
        let max_message_bytes = file.max_message_bytes.unwrap_or(MAX_MESSAGE_BYTES);
        let max_unacknowledged_bytes = file
            .max_unacknowledged_bytes
            .unwrap_or(DEFAULT_JOURNAL_BYTES);
        ensure!(
            (1..=MAX_MESSAGE_BYTES).contains(&max_message_bytes),
            "maxMessageBytes must be 1 to {MAX_MESSAGE_BYTES}"
        );
        ensure!(
            max_unacknowledged_bytes > max_message_bytes && max_unacknowledged_bytes < (1 << 53),
            "maxUnacknowledgedBytes must fit one message and its LF and be below 2^53"
        );
        let mut agents = Vec::with_capacity(file.agents.len());
        let mut definitions = BTreeMap::new();
        for def in file.agents {
            let mut spec = CommandSpec {
                argv: def.argv,
                cwd: None,
                env: def.env,
                secret_env: BTreeMap::new(),
                input: ExecInput::Pipe {},
                timeout_ms: None,
            };
            crate::exec::validate_command(&spec, "agent")?;
            ensure!(
                !spec
                    .env
                    .keys()
                    .any(|name| super::is_scrubbed_env_name(name)),
                "agent {} sets a daemon-reserved environment variable",
                def.agent_id
            );
            // Resolve before accepting any caller-selected cwd.
            let program = installed_program(&spec.argv[0], spec.env.get("PATH"))
                .with_context(|| format!("agent {}", def.agent_id))?;
            spec.argv[0] = program
                .into_os_string()
                .into_string()
                .map_err(|_| anyhow::anyhow!("agent executable path must be UTF-8"))?;
            let launch = AgentLaunch {
                argv: spec.argv,
                env: spec.env,
            };
            ensure!(
                definitions.insert(def.agent_id.clone(), launch).is_none(),
                "duplicate agentId {}",
                def.agent_id
            );
            agents.push(AgentDescriptor {
                agent_id: def.agent_id,
                display_name: def.display_name,
                driver: def.driver,
            });
        }
        Ok(Self {
            capabilities: AgentCapabilities {
                agents,
                tree: ProcessTree::PosixProcessGroup,
                termination: TerminationMode::GracefulThenKill,
            },
            definitions,
            limits: AgentLimits {
                max_message_bytes,
                max_read_entries: 256,
                max_read_bytes: MAX_MESSAGE_BYTES,
                max_unacknowledged_bytes,
                max_stderr_bytes: 64 * 1024,
                stop_grace_ms: 5000,
                read_lease_ms: AGENT_READ_LEASE.as_millis() as u64,
                record_retention_ms: AGENT_RECORD_RETENTION.as_millis() as u64,
                unread_retention_ms: AGENT_UNREAD_RETENTION.as_millis() as u64,
            },
        })
    }
}

fn installed_program(program: &str, configured_path: Option<&String>) -> Result<PathBuf> {
    let is_executable = |path: &Path| {
        path.is_file() && rustix::fs::access(path, rustix::fs::Access::EXEC_OK).is_ok()
    };
    let path = Path::new(program);
    if path.is_absolute() {
        ensure!(
            is_executable(path),
            "agent executable is missing or not executable: {program}"
        );
        return Ok(path.to_owned());
    }
    ensure!(
        path.file_name().is_some_and(|name| name == program),
        "agent executable must be an absolute path or a program name: {program}"
    );
    let search = configured_path
        .map(std::ffi::OsString::from)
        .or_else(|| std::env::var_os("PATH"));
    if let Some(search) = search {
        for directory in std::env::split_paths(&search).filter(|dir| dir.is_absolute()) {
            let candidate = directory.join(program);
            if is_executable(&candidate) {
                return Ok(candidate);
            }
        }
    }
    bail!("agent executable is missing from PATH: {program}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn definition() -> serde_json::Value {
        json!({"agentId": "terminal-agent", "displayName": "Terminal agent", "driver": "acp",
            "argv": ["sh", "-s"], "env": {"PATH": "/bin", "LOCAL_SETTING": "private"}})
    }

    #[test]
    fn resolves_installed_program_before_launch_and_only_advertises_its_descriptor() {
        let settings = AgentSettings::from_file(
            serde_json::from_value(json!({"agents":[definition()]})).unwrap(),
        )
        .unwrap();
        let definition = settings.definitions.values().next().unwrap();
        assert_eq!(definition.argv, ["/bin/sh", "-s"]);
        assert_eq!(definition.env["LOCAL_SETTING"], "private");
        assert_eq!(
            serde_json::to_value(&settings.capabilities.agents).unwrap(),
            json!([
                {"agentId":"terminal-agent","displayName":"Terminal agent","driver":"acp"}
            ])
        );
    }

    #[test]
    fn rejects_ambiguous_or_unlaunchable_definitions_and_unusable_limits() {
        let mut relative = definition();
        relative["argv"] = json!(["./sh"]);
        let mut missing = definition();
        missing["argv"] = json!(["no-such-installation"]);
        let mut reserved = definition();
        reserved["env"] = json!({"LIGHTSPEED_ENVD_REGISTRATION_KEY": "x"});
        for value in [
            json!({"agents":[relative]}),
            json!({"agents":[missing]}),
            json!({"agents":[reserved]}),
            json!({"agents":[definition(), definition()]}),
            json!({"agents":[], "maxMessageBytes":16, "maxUnacknowledgedBytes":16}),
        ] {
            assert!(AgentSettings::from_file(serde_json::from_value(value).unwrap()).is_err());
        }
    }
}
