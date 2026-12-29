//! Launch definitions owned by the environment operator, in `servers.json`
//! under envd's private state directory.
//!
//! The file has one section per kind of server, each a map from name to
//! definition. `agentServers` speak ACP and `mcpServers` speak MCP. Both use
//! the standard MCP stdio definition (`command`, `args`, `env`), so a file
//! holding only another client's `mcpServers` object loads as it is.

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
        exec::{CommandSpec, ExecInput},
        server::{ServerCapabilities, ServerDescriptor, ServerLimits},
    },
    ids::{ServerDriverId, ServerName},
    metadata::DisplayName,
};
use serde::Deserialize;

use crate::exec::same_env_name;

use super::SERVER_CONFIG_FILE_NAME;

const MAX_MESSAGE_BYTES: u64 = 8 * 1024 * 1024;
const DEFAULT_JOURNAL_BYTES: u64 = 1024 * 1024 * 1024;
/// A running instance nobody reads or writes is stopped after this. It
/// exceeds the runtime's idle stop, so a live consumer always stops its own
/// idle instance first.
const READ_LEASE: Duration = Duration::from_secs(30 * 60);
/// The longest idle window a keyed start may ask for. A keyed instance has
/// no owner to stop it, so the window is all that bounds an unused one.
const MAX_IDLE_STOP: Duration = READ_LEASE;
/// How long a timed-release journal keeps an entry: long enough for a
/// caller's retry to find its reply, short enough to hold little output.
const TIMED_RETENTION: Duration = Duration::from_secs(5 * 60);
/// How long a terminal, fully consumed instance keeps its record, journal
/// tail and send receipts.
const RECORD_RETENTION: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// How long a terminal instance nobody read to its end keeps the same. An
/// abandoned journal may hold `maxUnacknowledgedBytes`, so it cannot stay
/// for good.
const UNREAD_RETENTION: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// The sections of the file and the driver each one implies.
const SECTIONS: [(&str, &str); 2] = [("agentServers", "acp"), ("mcpServers", "mcp")];

#[derive(Clone)]
pub(crate) struct ServerLaunch {
    pub argv: Vec<String>,
    pub env: BTreeMap<String, String>,
    /// Variable of the server, to the variable of the environment it reads.
    pub env_from: BTreeMap<String, String>,
}

pub(crate) struct ServerSettings {
    pub capabilities: ServerCapabilities,
    pub definitions: BTreeMap<(ServerDriverId, ServerName), ServerLaunch>,
    pub limits: ServerLimits,
}

/// One server in the standard MCP stdio shape. `displayName` and `envFrom` are
/// the only additions. Unknown members are refused: ignoring one, such as another
/// client's `disabled`, would run a server its operator switched off.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct LaunchDefinition {
    command: String,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    env_from: BTreeMap<String, String>,
    #[serde(default, rename = "type")]
    transport: Option<String>,
    #[serde(default)]
    display_name: Option<DisplayName>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct LaunchFile {
    #[serde(default)]
    agent_servers: BTreeMap<String, serde_json::Value>,
    #[serde(default)]
    mcp_servers: BTreeMap<String, serde_json::Value>,
    max_message_bytes: Option<u64>,
    max_unacknowledged_bytes: Option<u64>,
}

impl ServerSettings {
    pub fn load(state_dir: &Path) -> Result<Option<Self>> {
        let path = state_dir.join(SERVER_CONFIG_FILE_NAME);
        let file: LaunchFile = match File::open(&path) {
            Ok(file) => serde_json::from_reader(std::io::BufReader::new(file))
                .with_context(|| format!("decode {}", path.display()))?,
            Err(error) if error.kind() == ErrorKind::NotFound => {
                if !crate::servers::ServerManager::has_records(state_dir)? {
                    return Ok(None);
                }
                // The previous catalog may have been removed; its instances are still readable.
                LaunchFile::default()
            }
            Err(error) => return Err(error).with_context(|| format!("open {}", path.display())),
        };
        Self::from_file(file)
            .with_context(|| format!("configure servers from {}", path.display()))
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
        let mut servers = Vec::new();
        let mut definitions = BTreeMap::new();
        for ((section, driver), entries) in SECTIONS
            .into_iter()
            .zip([file.agent_servers, file.mcp_servers])
        {
            let driver = ServerDriverId::new(driver).expect("section drivers are valid ids");
            for (name, definition) in entries {
                let entry = format!("{section}.{name}");
                let (descriptor, launch) =
                    server(&driver, &name, definition).with_context(|| entry.clone())?;
                definitions.insert((driver.clone(), descriptor.name.clone()), launch);
                servers.push(descriptor);
            }
        }
        Ok(Self {
            capabilities: ServerCapabilities {
                servers,
                tree: crate::process_group::TREE,
                termination: crate::process_group::TERMINATION,
            },
            definitions,
            limits: ServerLimits {
                max_message_bytes,
                max_read_entries: 256,
                max_read_bytes: MAX_MESSAGE_BYTES,
                max_unacknowledged_bytes,
                max_stderr_bytes: 64 * 1024,
                stop_grace_ms: if cfg!(windows) { 0 } else { 5_000 },
                read_lease_ms: READ_LEASE.as_millis() as u64,
                record_retention_ms: RECORD_RETENTION.as_millis() as u64,
                unread_retention_ms: UNREAD_RETENTION.as_millis() as u64,
                max_idle_stop_ms: MAX_IDLE_STOP.as_millis() as u64,
                timed_retention_ms: TIMED_RETENTION.as_millis() as u64,
            },
        })
    }
}

fn server(
    driver: &ServerDriverId,
    name: &str,
    definition: serde_json::Value,
) -> Result<(ServerDescriptor, ServerLaunch)> {
    let name = ServerName::new(name).context("server name")?;
    if let Some(members) = definition.as_object() {
        let remote = members.contains_key("url")
            || members
                .get("type")
                .is_some_and(|transport| transport != "stdio");
        ensure!(
            !remote,
            "only stdio servers run on an environment; add an HTTP server to the universe MCP catalog"
        );
    }
    let definition: LaunchDefinition = serde_json::from_value(definition)?;
    debug_assert!(definition.transport.is_none_or(|kind| kind == "stdio"));
    let mut argv = Vec::with_capacity(1 + definition.args.len());
    argv.push(definition.command);
    argv.extend(definition.args);
    let mut spec = CommandSpec {
        argv,
        cwd: None,
        env: definition.env,
        secret_env: BTreeMap::new(),
        secret_files: None,
        input: ExecInput::Pipe {},
        timeout_ms: None,
        folders: Vec::new(),
    };
    crate::exec::validate_command(&spec, "server")?;
    for name in definition
        .env_from
        .iter()
        .flat_map(|(name, source)| [name, source])
    {
        crate::exec::validate_env_name(name, "envFrom")?;
    }
    ensure!(
        !spec
            .env
            .keys()
            .chain(definition.env_from.keys())
            .chain(definition.env_from.values())
            .any(|name| crate::servers::is_reserved(name)),
        "uses a daemon-reserved environment variable"
    );
    let names: Vec<_> = spec.env.keys().chain(definition.env_from.keys()).collect();
    for (index, name) in names.iter().enumerate() {
        ensure!(
            !names[..index]
                .iter()
                .any(|other| same_env_name(name, other)),
            "sets {name} twice; use either env or envFrom"
        );
    }
    // Resolve before accepting any caller-selected cwd.
    let path = spec
        .env
        .iter()
        .find_map(|(name, value)| same_env_name(name, "PATH").then_some(value.as_str()));
    let program = installed_program(&spec.argv[0], path)?;
    spec.argv[0] = program
        .into_os_string()
        .into_string()
        .map_err(|_| anyhow::anyhow!("server executable path must be UTF-8"))?;
    let display_name = match definition.display_name {
        Some(display_name) => display_name,
        None => DisplayName::new(name.as_str()).context("displayName defaulted from the name")?,
    };
    Ok((
        ServerDescriptor {
            driver: driver.clone(),
            name,
            display_name,
        },
        ServerLaunch {
            argv: spec.argv,
            env: spec.env,
            env_from: definition.env_from,
        },
    ))
}

fn is_executable(path: &Path) -> bool {
    #[cfg(windows)]
    {
        path.is_file()
    }
    #[cfg(not(windows))]
    {
        path.is_file() && rustix::fs::access(path, rustix::fs::Access::EXEC_OK).is_ok()
    }
}

fn installed_program(program: &str, configured_path: Option<&str>) -> Result<PathBuf> {
    let path = Path::new(program);
    ensure!(
        path.is_absolute() || path.file_name().is_some_and(|name| name == program),
        "server executable must be an absolute path or a program name: {program}"
    );
    #[cfg(windows)]
    let executable = crate::exec::windows::executable_name(path)?;
    #[cfg(windows)]
    let path = executable.as_path();
    if path.is_absolute() {
        ensure!(
            is_executable(path),
            "server executable is missing or not executable: {program}"
        );
        return Ok(path.to_owned());
    }
    let search = configured_path
        .map(std::ffi::OsString::from)
        .or_else(|| std::env::var_os("PATH"));
    if let Some(search) = search {
        for directory in std::env::split_paths(&search).filter(|dir| dir.is_absolute()) {
            let candidate = directory.join(path);
            if is_executable(&candidate) {
                return Ok(candidate);
            }
        }
    }
    bail!("server executable is missing from PATH: {program}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn test_program() -> PathBuf {
        #[cfg(windows)]
        {
            PathBuf::from(std::env::var_os("SystemRoot").unwrap())
                .join("System32/WindowsPowerShell/v1.0/powershell.exe")
        }
        #[cfg(not(windows))]
        {
            PathBuf::from("/bin/sh")
        }
    }

    fn definition() -> serde_json::Value {
        let program = test_program();
        let path_name = if cfg!(windows) { "Path" } else { "PATH" };
        json!({"displayName": "Terminal server", "command": program.file_stem().unwrap().to_str().unwrap(),
            "args": ["a test argument"],
            "env": {path_name: program.parent().unwrap(), "LOCAL_SETTING": "private"}})
    }

    fn settings(file: serde_json::Value) -> Result<ServerSettings> {
        ServerSettings::from_file(serde_json::from_value(file)?)
    }

    #[test]
    fn resolves_installed_program_before_launch_and_only_advertises_its_descriptor() {
        let settings = settings(json!({"agentServers": {"terminal": definition()}})).unwrap();
        let definition = settings.definitions.values().next().unwrap();
        assert_eq!(Path::new(&definition.argv[0]), test_program());
        assert_eq!(definition.argv[1..], ["a test argument"]);
        assert_eq!(definition.env["LOCAL_SETTING"], "private");
        assert_eq!(
            serde_json::to_value(&settings.capabilities.servers).unwrap(),
            json!([
                {"driver":"acp","name":"terminal","displayName":"Terminal server"}
            ])
        );
    }

    #[test]
    fn a_standard_mcp_servers_file_loads_as_it_is() {
        let settings = settings(json!({
            "mcpServers": {
                "shell": {"type": "stdio", "command": test_program(), "args": ["-s"], "env": {"A": "${B}"}},
                "bare": {"command": test_program()}
            }
        }))
        .unwrap();
        assert_eq!(
            serde_json::to_value(&settings.capabilities.servers).unwrap(),
            json!([
                {"driver":"mcp","name":"bare","displayName":"bare"},
                {"driver":"mcp","name":"shell","displayName":"shell"}
            ])
        );
        let key = (
            ServerDriverId::new("mcp").unwrap(),
            ServerName::new("shell").unwrap(),
        );
        // Values are literal: nothing expands a variable reference.
        assert_eq!(settings.definitions[&key].env["A"], "${B}");
    }

    #[test]
    fn sections_set_the_driver_and_share_names_without_clashing() {
        let settings = settings(json!({
            "agentServers": {"tool": definition()},
            "mcpServers": {"tool": definition()}
        }))
        .unwrap();
        let drivers: Vec<_> = settings
            .capabilities
            .servers
            .iter()
            .map(|server| (server.driver.as_str(), server.name.as_str()))
            .collect();
        assert_eq!(drivers, [("acp", "tool"), ("mcp", "tool")]);
        assert_eq!(settings.definitions.len(), 2);
    }

    #[test]
    fn a_definition_envd_cannot_honor_stops_startup_and_names_its_entry() {
        for (member, value, reason) in [
            (
                "url",
                json!("https://example.test/mcp"),
                "only stdio servers",
            ),
            ("type", json!("http"), "only stdio servers"),
            ("type", json!("sse"), "only stdio servers"),
            ("disabled", json!(true), "unknown field `disabled`"),
            ("argv", json!(["sh"]), "unknown field `argv`"),
        ] {
            let mut entry = definition();
            entry[member] = value;
            let error = settings(json!({"mcpServers": {"browser": entry}}))
                .err()
                .unwrap_or_else(|| panic!("{member} was accepted"));
            let message = format!("{error:#}");
            assert!(message.contains("mcpServers.browser"), "{message}");
            assert!(message.contains(reason), "{message}");
        }
    }

    #[test]
    fn rejects_ambiguous_or_unlaunchable_definitions_and_unusable_limits() {
        let mut relative = definition();
        relative["command"] = json!("./sh");
        let mut missing = definition();
        missing["command"] = json!("no-such-installation");
        let mut reserved = definition();
        reserved["env"] = json!({"LIGHTSPEED_ENVD_REGISTRATION_KEY": "x"});
        // envd alone says which key a process serves.
        let mut keyed = definition();
        keyed["env"] = json!({"LIGHTSPEED_SERVER_KEY": "someone-else"});
        let mut renamed_reserved = definition();
        renamed_reserved["envFrom"] = json!({"LIGHTSPEED_SERVER_KEY": "KEY"});
        let mut from_reserved = definition();
        from_reserved["envFrom"] = json!({"KEY": "LIGHTSPEED_ENVD_REGISTRATION_KEY"});
        let mut twice = definition();
        twice["envFrom"] = json!({"LOCAL_SETTING": "OTHER"});
        let mut commandless = definition();
        commandless.as_object_mut().unwrap().remove("command");
        for value in [
            json!({"agentServers": {"one": relative}}),
            json!({"agentServers": {"one": missing}}),
            json!({"mcpServers": {"one": reserved}}),
            json!({"mcpServers": {"one": keyed}}),
            json!({"mcpServers": {"one": renamed_reserved}}),
            json!({"mcpServers": {"one": from_reserved}}),
            json!({"mcpServers": {"one": twice}}),
            json!({"mcpServers": {"one": commandless}}),
            json!({"mcpServers": {"not a name": definition()}}),
            json!({"agents": []}),
            json!({"maxMessageBytes":16, "maxUnacknowledgedBytes":16}),
        ] {
            assert!(settings(value.clone()).is_err(), "{value}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_requires_a_native_executable_and_reserves_the_server_key_ignoring_case() {
        let mut batch = definition();
        batch["command"] = json!("npx.cmd");
        let error = settings(json!({"mcpServers": {"batch": batch}}))
            .err()
            .unwrap();
        assert!(format!("{error:#}").contains("requires an .exe"));

        let mut keyed = definition();
        keyed["env"]["Lightspeed_Server_Key"] = json!("operator-set");
        let error = settings(json!({"mcpServers": {"keyed": keyed}}))
            .err()
            .unwrap();
        assert!(format!("{error:#}").contains("daemon-reserved environment variable"));
    }
}
