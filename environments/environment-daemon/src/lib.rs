pub mod config;
pub mod dispatch;
mod exec;
pub mod filesystem;
mod folders;
pub mod identity;
mod platform;
pub mod process;
mod process_group;
mod redaction;
pub mod registration;
mod secrets;
pub mod server;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
mod servers;
mod state_db;
pub mod upgrade;
#[cfg(windows)]
mod windows_security;

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Instant,
};

use anyhow::Context as _;
use environment_protocol::{
    ENVD_PROTOCOL_REVISION, ENVD_PROTOCOL_VERSION,
    bootstrap::BuildFacts,
    bytes::encode_hex,
    data::{
        handshake::{
            DataCapabilities, DataLimits, FilesystemCapabilities, FilesystemLimits,
            FolderCapabilities, FolderCeilings, GlobCeilings, InitializeResponse,
            ProcessCapabilities, ProcessLimits, ScanCeilings, SearchCeilings, SecretCapabilities,
        },
        idle::GetIdleResponse,
        platform::{InterruptCapabilities, PlatformFacts},
    },
    error::{Capability, ProtocolError},
    handshake::{ImplementationInfo, Plane},
    ids::DaemonInstanceId,
    paths::EnvironmentPath,
};
use tokio_util::sync::CancellationToken;

use crate::{
    config::DaemonConfig,
    filesystem::{Confinement, FilesystemConfig, LocalFileSystem, Protected},
    folders::{FolderConfig, FolderGate, FolderManager},
    process::{ProcessConfig, ProcessManager},
    secrets::SecretFiles,
};

/// Product name in `serverInfo`, the registration `implementation` and
/// `--print-build`.
pub const DAEMON_NAME: &str = "lightspeed-envd";

/// Everything one daemon serves. Cheap to clone; every clone shares the
/// same managers, activity clock and shutdown token.
#[derive(Clone)]
pub struct DaemonRuntime {
    inner: Arc<RuntimeInner>,
}

struct RuntimeInner {
    platform: PlatformFacts,
    config: DaemonConfig,
    instance_id: DaemonInstanceId,
    server_info: ImplementationInfo,
    capabilities: DataCapabilities,
    limits: DataLimits,
    default_cwd: EnvironmentPath,
    home_directory: Option<EnvironmentPath>,
    confinement: Arc<Confinement>,
    filesystem: LocalFileSystem,
    folders: FolderGate,
    processes: ProcessManager,
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    servers: Option<servers::ServerManager>,
    next_connection_id: AtomicU64,
    activity: Arc<ActivityClock>,
    shutdown: CancellationToken,
    /// Declared last, so the claim on the state directory outlives the
    /// managers' connections.
    _state_owner: state_db::StateOwner,
}

/// Monotonic record of the data-plane activity. Deliberately not a
/// wall-clock timestamp: after a freeze or snapshot restore the guest clock
/// is stale, while `Instant` differences stay meaningful.
///
/// Only requests count. A connection that nobody uses, however long it stays
/// open, leaves the clock alone.
pub struct ActivityClock {
    state: Mutex<Activity>,
}

struct Activity {
    last: Instant,
    /// Requests that use the environment and are still being answered.
    uses: usize,
}

impl ActivityClock {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(Activity {
                last: Instant::now(),
                uses: 0,
            }),
        }
    }

    pub fn touch(&self) {
        self.state().last = Instant::now();
    }

    /// Hold the clock at zero until the returned value is dropped.
    pub fn begin_use(self: &Arc<Self>) -> UseHold {
        self.state().uses += 1;
        UseHold(self.clone())
    }

    pub fn idle_for(&self) -> std::time::Duration {
        let state = self.state();
        if state.uses > 0 {
            std::time::Duration::ZERO
        } else {
            state.last.elapsed()
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, Activity> {
        self.state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }
}

impl Default for ActivityClock {
    fn default() -> Self {
        Self::new()
    }
}

/// One request that uses the environment; see [`ActivityClock::begin_use`].
pub struct UseHold(Arc<ActivityClock>);

impl Drop for UseHold {
    fn drop(&mut self) {
        let mut state = self.0.state();
        state.uses -= 1;
        state.last = Instant::now();
    }
}

/// Pick the process-level rustls provider once. The daemon's own gateway
/// dials name their provider explicitly; this covers `reqwest`, which does
/// not. A workspace build links both `ring` and `aws-lc-rs`, and without a
/// chosen default rustls panics on first use. Idempotent: a second install
/// is refused and ignored.
pub fn install_crypto_provider() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
}

impl DaemonRuntime {
    /// Build the managers over one shared [`Confinement`]. State is restricted
    /// to the execution account (`0700` on Unix, user/SYSTEM ACL on Windows).
    pub fn new(mut config: DaemonConfig) -> anyhow::Result<Self> {
        install_crypto_provider();
        config.state_dir = config::prepare_state_dir(&config.state_dir)?;
        let state_owner = state_db::acquire(&config.state_dir)?;
        let default_cwd = environment_path(&config.cwd).context("cwd")?;
        let home_directory = home_directory(&config);
        let instance_id = mint_instance_id()?;
        let activity = Arc::new(ActivityClock::new());
        let capabilities = data_capabilities(&config);
        let mut limits = data_limits();
        if capabilities.folder.is_none() {
            limits.folder = None;
        }
        // File operations reach whatever the filesystem root holds, and
        // the root is `/` unless configured: the kernel filesystems and the
        // registration key are refused under any root.
        let protected = Protected::for_daemon(
            config
                .registration
                .as_ref()
                .and_then(|registration| registration.registration_key_file.as_deref()),
            &[config.fs_root.as_path(), config.cwd.as_path()],
        );
        let confinement = Arc::new(
            Confinement::protecting(config.fs_root.clone(), config.state_dir.clone(), protected)
                .map_err(|error| anyhow::anyhow!("filesystem confinement: {error}"))?,
        );
        let secrets = Arc::new(SecretFiles::new(&config.state_dir));
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        let (servers, capabilities, limits) = {
            let mut capabilities = capabilities;
            let mut limits = limits;
            let manager = match config::servers::ServerSettings::load(&config.state_dir)? {
                Some(settings) => {
                    let manager = servers::ServerManager::new(servers::ServerConfig {
                        definitions: settings.definitions,
                        cwd: config.cwd.clone(),
                        state_dir: config.state_dir.clone(),
                        confinement: confinement.clone(),
                        secrets: secrets.clone(),
                        scrubbed_env: config.scrubbed_env.clone(),
                        #[cfg(not(windows))]
                        instance_id: instance_id.clone(),
                        limits: settings.limits.clone(),
                        max_wait_ms: limits.max_wait_ms,
                        activity: activity.clone(),
                    })
                    .context("server manager")?;
                    capabilities.server = Some(settings.capabilities);
                    limits.server = Some(settings.limits);
                    Some(manager)
                }
                None => None,
            };
            (manager, capabilities, limits)
        };
        #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
        anyhow::ensure!(
            !config
                .state_dir
                .join(config::SERVER_CONFIG_FILE_NAME)
                .try_exists()?,
            "configured server supervision requires Linux, macOS, or Windows"
        );
        let filesystem = LocalFileSystem::new(FilesystemConfig {
            confinement: confinement.clone(),
            cwd: config.cwd.clone(),
            writable: !config.read_only_fs,
            limits: limits.filesystem.clone(),
        })
        .map_err(|error| anyhow::anyhow!("filesystem: {error}"))?;
        let folders = limits
            .folder
            .filter(|_| capabilities.folder.is_some())
            .map(|ceilings| {
                FolderManager::new(FolderConfig {
                    confinement: confinement.clone(),
                    cwd: default_cwd.clone(),
                    state_dir: config.state_dir.clone(),
                    limits: ceilings,
                    max_wait_ms: limits.max_wait_ms,
                })
            })
            .transpose()
            .context("folder manager")?;
        let folders = FolderGate::new(folders);
        let processes = ProcessManager::new(ProcessConfig {
            cwd: config.cwd.clone(),
            confinement: confinement.clone(),
            state_dir: config.state_dir.clone(),
            secrets: secrets.clone(),
            scrubbed_env: config.scrubbed_env.clone(),
            instance_id: instance_id.clone(),
            limits: limits.process.clone(),
            max_wait_ms: limits.max_wait_ms,
            pty_supported: PTY_SUPPORTED,
            folders: folders.clone(),
        })
        .context("process manager")?;
        Ok(Self {
            inner: Arc::new(RuntimeInner {
                platform: platform::facts(&config.scrubbed_env),
                config,
                instance_id,
                server_info: server_info(),
                capabilities,
                limits,
                default_cwd,
                home_directory,
                confinement,
                filesystem,
                folders,
                processes,
                #[cfg(any(target_os = "linux", target_os = "macos", windows))]
                servers,
                next_connection_id: AtomicU64::new(1),
                activity,
                shutdown: CancellationToken::new(),
                _state_owner: state_owner,
            }),
        })
    }

    /// Hold the idle clock while a request that uses the environment is
    /// answered.
    pub fn begin_use(&self) -> UseHold {
        self.inner.activity.begin_use()
    }

    /// `env/getIdle`: zero idle time while any process is still
    /// executing or any leftover process group has live members, otherwise
    /// the time since the last `use` request was answered. Live work keeps the clock
    /// fresh so a long-running command that finishes starts the idle countdown
    /// from its end, not its start. A leftover group is a service a command
    /// started and left running, such as a dev server, so it holds the
    /// environment awake like running work.
    pub async fn idle_report(&self) -> GetIdleResponse {
        let running_process_count = self.inner.processes.running_count().await;
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        let running_server_count = self
            .inner
            .servers
            .as_ref()
            .map_or(0, servers::ServerManager::running_count);
        #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
        let running_server_count = 0;
        let leftover_process_group_count = self.inner.processes.leftover_group_count();
        let working = running_process_count > 0
            || running_server_count > 0
            || leftover_process_group_count > 0;
        if working {
            self.inner.activity.touch();
        }
        let idle_for_ms = if working {
            0
        } else {
            u64::try_from(self.inner.activity.idle_for().as_millis()).unwrap_or(u64::MAX)
        };
        GetIdleResponse {
            idle_for_ms,
            running_process_count,
            running_server_count,
            leftover_process_group_count,
        }
    }

    /// The data-plane `initialize` response; identical on every connection
    /// of this daemon instance.
    pub fn initialize_response(&self) -> InitializeResponse {
        InitializeResponse {
            protocol_version: ENVD_PROTOCOL_VERSION,
            protocol_revision: ENVD_PROTOCOL_REVISION,
            plane: Plane::Data,
            daemon_instance_id: self.inner.instance_id.clone(),
            server_info: self.inner.server_info.clone(),
            platform: self.inner.platform.clone(),
            capabilities: self.inner.capabilities.clone(),
            limits: self.inner.limits.clone(),
            default_cwd: self.inner.default_cwd.clone(),
            home_directory: self.inner.home_directory.clone(),
        }
    }

    /// `capabilityUnavailable` unless this daemon serves `capability`.
    pub fn require_capability(&self, capability: Capability) -> Result<(), ProtocolError> {
        if dispatch::has_capability(&self.inner.capabilities, capability) {
            return Ok(());
        }
        Err(ProtocolError::capability_unavailable(
            capability,
            format!("this daemon does not serve {}", capability_name(capability)),
        ))
    }

    pub fn config(&self) -> &DaemonConfig {
        &self.inner.config
    }

    pub fn instance_id(&self) -> &DaemonInstanceId {
        &self.inner.instance_id
    }

    pub fn server_info(&self) -> &ImplementationInfo {
        &self.inner.server_info
    }

    pub fn capabilities(&self) -> &DataCapabilities {
        &self.inner.capabilities
    }

    pub fn limits(&self) -> &DataLimits {
        &self.inner.limits
    }

    pub fn confinement(&self) -> &Arc<Confinement> {
        &self.inner.confinement
    }

    /// Daemon-unique, increasing connection number.
    pub fn next_connection_id(&self) -> u64 {
        self.inner
            .next_connection_id
            .fetch_add(1, Ordering::Relaxed)
    }

    /// Cancelled when the daemon begins a deliberate shutdown: listeners stop
    /// accepting, data connections end and the registration channel says
    /// goodbye.
    pub fn shutdown(&self) -> &CancellationToken {
        &self.inner.shutdown
    }

    pub fn filesystem(&self) -> &LocalFileSystem {
        &self.inner.filesystem
    }

    pub(crate) fn folders(&self) -> &FolderGate {
        &self.inner.folders
    }

    pub fn processes(&self) -> &ProcessManager {
        &self.inner.processes
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    fn servers(&self) -> Result<&servers::ServerManager, ProtocolError> {
        self.inner.servers.as_ref().ok_or_else(|| {
            ProtocolError::capability_unavailable(
                Capability::Server,
                "no server catalog is configured",
            )
        })
    }

    /// Stop every supervised server before the daemon exits.
    pub(crate) async fn shutdown_servers(&self) {
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        if let Some(manager) = &self.inner.servers {
            manager.shutdown_and_wait().await;
        }
    }
}

/// Unix portable-pty and the native Windows ConPTY backend.
const PTY_SUPPORTED: bool = cfg!(any(unix, windows));

fn data_capabilities(config: &DaemonConfig) -> DataCapabilities {
    if !cfg!(any(unix, windows)) {
        return DataCapabilities::default();
    }
    let tree = process_group::TREE;
    let termination = process_group::TERMINATION;
    DataCapabilities {
        filesystem: Some(FilesystemCapabilities {
            write: !config.read_only_fs,
        }),
        process: Some(ProcessCapabilities {
            pty: PTY_SUPPORTED,
            tree,
            interrupt: InterruptCapabilities {
                pipe: cfg!(unix),
                pty: PTY_SUPPORTED,
            },
            termination,
        }),
        server: None,
        // Every sync writes to the folder, whatever its direction.
        folder: (!config.read_only_fs).then_some(FolderCapabilities { edit: true }),
        // The files go to the state directory, which every daemon has.
        secrets: Some(SecretCapabilities {
            file: true,
            hidden: false,
        }),
    }
}

const KIB: u64 = 1024;
const MIB: u64 = 1024 * KIB;
const GIB: u64 = 1024 * MIB;
const TIB: u64 = 1024 * GIB;

/// The ceilings envd enforces and advertises. Every response they allow
/// fits below `MAX_MESSAGE_BYTES` after base64.
pub fn data_limits() -> DataLimits {
    DataLimits {
        max_concurrent_requests: 32,
        max_wait_ms: 1_800_000,
        server: None,
        folder: Some(FolderCeilings {
            max_folders: 64,
            // Files of a workspace, and as many directories.
            max_entries: 200_000,
            max_file_bytes: TIB,
            max_page_entries: 10_000,
            max_content_bytes: 8 * MIB,
            max_left_behind: 1_000,
            max_counted_files: 100_000,
        }),
        process: ProcessLimits {
            max_read_bytes: 4 * MIB,
            max_retained_output_bytes: MIB,
            retention_after_exit_ms: 60_000,
            unread_retention_ms: 7_200_000,
            max_exited_retained_bytes: 64 * MIB,
            terminate_grace_ms: if cfg!(windows) { 0 } else { 5_000 },
            max_input_queue_bytes: MIB,
        },
        filesystem: FilesystemLimits {
            max_read_file_bytes: 8 * MIB,
            max_write_file_bytes: 8 * MIB,
            max_directory_entries: 1_000,
            search: SearchCeilings {
                max_matches: 10_000,
                max_files: 100_000,
                max_bytes: GIB,
                max_duration_ms: 60_000,
                max_line_bytes: 4_096,
            },
            glob: GlobCeilings {
                max_matches: 100_000,
                max_files: 1_000_000,
                max_duration_ms: 60_000,
            },
            scan: ScanCeilings {
                max_roots: 32,
                max_patterns: 32,
                max_entries: 10_000,
                max_file_bytes: 256 * KIB,
                max_total_bytes: 4 * MIB,
                max_duration_ms: 30_000,
            },
        },
    }
}

fn capability_name(capability: Capability) -> &'static str {
    match capability {
        Capability::Filesystem => "the filesystem family",
        Capability::FilesystemWrite => "filesystem writes",
        Capability::Folder => "connected folders",
        Capability::FolderEdit => "connected folders that can be edited",
        Capability::Process => "the process family",
        Capability::ProcessPty => "process PTYs",
        Capability::Server => "the server family",
        Capability::Power => "power control",
        Capability::Ingress => "ingress",
        Capability::Network => "network rules",
        Capability::SecretFile => "secrets as files",
        Capability::SecretHidden => "hidden secrets",
        Capability::Unknown => "this capability",
    }
}

/// `daemonInstanceId`: `envd_` and 32 random hex digits, minted per start.
fn mint_instance_id() -> anyhow::Result<DaemonInstanceId> {
    let mut bytes = [0u8; 16];
    rand::TryRng::try_fill_bytes(&mut rand::rngs::SysRng, &mut bytes)
        .context("generate daemon instance id")?;
    Ok(DaemonInstanceId::new(format!(
        "envd_{}",
        encode_hex(&bytes)
    ))?)
}

fn environment_path(path: &std::path::Path) -> anyhow::Result<EnvironmentPath> {
    #[cfg(windows)]
    let native_path = windows_security::local_drive_path(path)?;
    #[cfg(windows)]
    let path = native_path.as_path();
    let text = path
        .to_str()
        .with_context(|| format!("{} is not UTF-8", path.display()))?;
    Ok(EnvironmentPath::from_native(
        text,
        if cfg!(windows) {
            environment_protocol::paths::PathConvention::Windows
        } else {
            environment_protocol::paths::PathConvention::Posix
        },
    )?)
}

/// `$HOME` when it is a valid path inside the filesystem root.
fn home_directory(config: &DaemonConfig) -> Option<EnvironmentPath> {
    #[cfg(not(windows))]
    let home = std::env::var_os("HOME")?;
    #[cfg(not(windows))]
    let home = std::path::PathBuf::from(home);
    #[cfg(windows)]
    let home = windows_security::user_home().ok()?;
    if !home.starts_with(&config.fs_root) {
        return None;
    }
    environment_path(&home).ok()
}

/// `serverInfo` and the registration `implementation`: this build's facts,
/// leaving out any the build left empty.
pub fn server_info() -> ImplementationInfo {
    let info = ImplementationInfo::new(DAEMON_NAME).expect("the daemon name is a valid field");
    let info = match info
        .clone()
        .with_version(release_info::ENVIRONMENTS.version)
    {
        Ok(with) => with,
        Err(_) => info,
    };
    let info = match info.clone().with_git_sha(release_info::GIT_SHA) {
        Ok(with) => with,
        Err(_) => info,
    };
    match info.clone().with_target(release_info::TARGET) {
        Ok(with) => with,
        Err(_) => info,
    }
}

/// What `--print-build` prints: the facts an orchestrator checks a
/// downloaded daemon against the deployment's discovery document with.
pub fn build_facts() -> BuildFacts {
    BuildFacts {
        name: DAEMON_NAME.to_owned(),
        version: release_info::ENVIRONMENTS.version.to_owned(),
        git_sha: release_info::GIT_SHA.to_owned(),
        target: release_info::TARGET.to_owned(),
        protocol_version: ENVD_PROTOCOL_VERSION,
        protocol_revision: ENVD_PROTOCOL_REVISION,
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;

    pub(crate) fn shell(posix: &str, windows: &str) -> Vec<String> {
        if cfg!(windows) {
            [
                "powershell.exe",
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                windows,
            ]
            .into_iter()
            .map(str::to_owned)
            .collect()
        } else {
            ["/bin/sh", "-c", posix]
                .into_iter()
                .map(str::to_owned)
                .collect()
        }
    }

    /// A runtime rooted in a fresh temporary directory, its state dir
    /// beside the root rather than inside it.
    pub(crate) fn runtime() -> (tempfile::TempDir, DaemonRuntime) {
        runtime_with(|_| {})
    }

    pub(crate) fn runtime_with(
        adjust: impl FnOnce(&mut DaemonConfig),
    ) -> (tempfile::TempDir, DaemonRuntime) {
        let temp = tempfile::tempdir().expect("tempdir");
        let base = temp.path().canonicalize().expect("canonical temp");
        #[cfg(windows)]
        let base = windows_security::local_drive_path(&base).expect("local test path");
        let root = base.join("root");
        let state = base.join("state");
        std::fs::create_dir_all(&root).expect("root");
        std::fs::create_dir_all(&state).expect("state");
        let mut config = DaemonConfig {
            listen: None,
            cwd: root.clone(),
            fs_root: root,
            state_dir: state,
            read_only_fs: false,
            registration: None,
            scrubbed_env: vec!["LIGHTSPEED_ENVD_REGISTRATION_KEY".to_owned()],
        };
        adjust(&mut config);
        let runtime = DaemonRuntime::new(config).expect("runtime");
        (temp, runtime)
    }
}

#[cfg(test)]
mod tests {
    use environment_protocol::{
        data::handshake::DataLimits,
        error::ProtocolErrorKind,
        limits::{MAX_MESSAGE_BYTES, MIN_CONCURRENT_REQUESTS},
        manifest::{EnvGetIdle, ProcessStart, ProcessTerminate},
    };
    use serde_json::json;

    use super::{test_support::runtime, *};
    use crate::dispatch::{RequestContext, handle_request};

    async fn call(
        runtime: &DaemonRuntime,
        method: &str,
        params: serde_json::Value,
    ) -> serde_json::Value {
        handle_request(runtime, &RequestContext::detached(), method, params)
            .await
            .unwrap_or_else(|error| panic!("{method}: {error}"))
            .value
    }

    #[test]
    fn instance_ids_are_random_per_start_and_use_the_general_grammar() {
        let first = mint_instance_id().unwrap();
        let second = mint_instance_id().unwrap();
        assert_ne!(first, second);
        assert!(first.as_str().starts_with("envd_"));
        assert_eq!(first.as_str().len(), "envd_".len() + 32);
    }

    /// Every advertised ceiling keeps its worst-case response, base64
    /// included, below the message limit.
    #[test]
    fn advertised_payload_ceilings_fit_the_message_limit() {
        let limits: DataLimits = data_limits();
        let base64 = |bytes: u64| bytes.div_ceil(3) * 4;
        for (name, bytes) in [
            ("fs.readFile", limits.filesystem.max_read_file_bytes),
            ("fs.writeFile", limits.filesystem.max_write_file_bytes),
            (
                "folder.readContent",
                limits.folder.expect("folders").max_content_bytes,
            ),
            ("process.read", limits.process.max_read_bytes),
        ] {
            assert!(base64(bytes) < MAX_MESSAGE_BYTES * 3 / 4, "{name}");
        }
        assert!(limits.max_concurrent_requests >= MIN_CONCURRENT_REQUESTS);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn initialize_reports_the_instance_cwd_and_capability_families() {
        let (_temp, runtime) = runtime();
        let response = runtime.initialize_response();
        response
            .validate_platform()
            .expect("consistent platform facts");
        assert_eq!(response.protocol_version, ENVD_PROTOCOL_VERSION);
        assert_eq!(response.plane, Plane::Data);
        assert_eq!(&response.daemon_instance_id, runtime.instance_id());
        assert_eq!(
            response.default_cwd,
            environment_path(&runtime.config().cwd).unwrap()
        );
        let filesystem = response.capabilities.filesystem.expect("filesystem");
        assert!(filesystem.write);
        assert!(response.capabilities.process.is_some());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_read_only_daemon_refuses_writes_before_any_side_effect() {
        let (_temp, runtime) = super::test_support::runtime_with(|config| {
            config.read_only_fs = true;
        });
        let path = runtime.config().cwd.join("written");
        let error = handle_request(
            &runtime,
            &RequestContext::detached(),
            "fs/writeFile",
            json!({"path": environment_path(&path).unwrap(), "data": "aGk="}),
        )
        .await
        .unwrap_err();
        assert_eq!(error.kind(), ProtocolErrorKind::CapabilityUnavailable);
        assert!(!path.exists());
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn a_serving_daemon_keeps_its_registration_key_file_from_file_requests() {
        let mut key_file = None;
        let (_temp, runtime) = super::test_support::runtime_with(|config| {
            let key = config.cwd.join("registration-key");
            std::fs::write(&key, "lsrk_secret").expect("key");
            let mut registration = config::RegistrationConfig::new(
                "wss://gateway.example/environments/connect".to_owned(),
                "https://gateway.example/.well-known/lightspeed-envd".to_owned(),
            );
            registration.registration_key_file = Some(key.clone());
            config.registration = Some(registration);
            key_file = Some(key);
        });
        let key_file = key_file.expect("configured");
        for (method, params) in [
            (
                "fs/readFile",
                json!({"path": environment_path(&key_file).unwrap(), "maxBytes": 1024}),
            ),
            (
                "fs/getMetadata",
                json!({"path": environment_path(&key_file).unwrap()}),
            ),
            (
                "fs/remove",
                json!({"path": environment_path(&key_file).unwrap()}),
            ),
        ] {
            let error = handle_request(&runtime, &RequestContext::detached(), method, params)
                .await
                .unwrap_err();
            assert!(
                matches!(
                    error.data,
                    environment_protocol::error::ErrorData::PermissionDenied {
                        reason: Some(environment_protocol::error::PermissionReason::DaemonState)
                    }
                ),
                "{method}: {error}"
            );
        }
        assert_eq!(std::fs::read(&key_file).expect("key"), b"lsrk_secret");
        // The working directory around it is served as before.
        let neighbour = runtime.config().cwd.join("notes");
        std::fs::write(&neighbour, "notes").expect("notes");
        let read = call(
            &runtime,
            "fs/readFile",
            json!({"path": environment_path(&neighbour).unwrap(), "maxBytes": 1024}),
        )
        .await;
        assert_eq!(read["fileSize"], 5);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn idle_report_holds_zero_while_a_process_runs_and_resets_on_use() {
        let (_temp, runtime) = runtime();
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        let quiet: GetIdleResponse =
            serde_json::from_value(call(&runtime, EnvGetIdle::NAME, json!({})).await).unwrap();
        assert!(quiet.idle_for_ms >= 30, "idle_for_ms={}", quiet.idle_for_ms);
        assert_eq!(quiet.running_process_count, 0);

        call(
            &runtime,
            ProcessStart::NAME,
            json!({
                "processId": "sleeper",
                "command": {"argv": test_support::shell("sleep 30", "Start-Sleep -Seconds 30"), "timeoutMs": 60000},
            }),
        )
        .await;
        let busy = runtime.idle_report().await;
        assert_eq!(busy.running_process_count, 1);
        assert_eq!(busy.idle_for_ms, 0);

        call(
            &runtime,
            ProcessTerminate::NAME,
            json!({"processId": "sleeper", "signal": "kill"}),
        )
        .await;
        for _ in 0..100 {
            if runtime.idle_report().await.running_process_count == 0 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let after = runtime.idle_report().await;
        assert_eq!(after.running_process_count, 0);
        assert!(after.idle_for_ms < 5_000);
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn a_leftover_process_group_holds_the_idle_clock_like_running_work() {
        let (_temp, runtime) = runtime();
        call(
            &runtime,
            ProcessStart::NAME,
            json!({
                "processId": "service",
                "command": {
                    "argv": ["/bin/sh", "-c", "nohup sleep 30 >/dev/null 2>&1 & echo $! > leftover.pid; exit 0"],
                    "timeoutMs": 60000,
                },
            }),
        )
        .await;
        let mut held = runtime.idle_report().await;
        for _ in 0..250 {
            if held.running_process_count == 0 && held.leftover_process_group_count == 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            held = runtime.idle_report().await;
        }
        assert_eq!(held.running_process_count, 0, "the root exited");
        assert_eq!(held.leftover_process_group_count, 1);
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(
            runtime.idle_report().await.idle_for_ms,
            0,
            "a leftover service keeps the environment awake"
        );

        let pid: i32 = std::fs::read_to_string(runtime.config().cwd.join("leftover.pid"))
            .expect("pid file")
            .trim()
            .parse()
            .expect("pid");
        let _ = rustix::process::kill_process(
            rustix::process::Pid::from_raw(pid).expect("pid"),
            rustix::process::Signal::KILL,
        );
        let mut released = runtime.idle_report().await;
        for _ in 0..250 {
            if released.leftover_process_group_count == 0 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            released = runtime.idle_report().await;
        }
        assert_eq!(released.leftover_process_group_count, 0);
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        let idle = runtime.idle_report().await.idle_for_ms;
        assert!(
            (30..5_000).contains(&idle),
            "the clock restarts when the last leftover ends: idle_for_ms={idle}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_request_that_uses_the_environment_holds_the_idle_clock_until_it_is_answered() {
        let (_temp, runtime) = runtime();
        let requests = [runtime.begin_use(), runtime.begin_use()];
        tokio::time::sleep(std::time::Duration::from_millis(40)).await;
        for request in requests {
            assert_eq!(runtime.idle_report().await.idle_for_ms, 0);
            drop(request);
        }
        tokio::time::sleep(std::time::Duration::from_millis(40)).await;
        let idle = runtime.idle_report().await.idle_for_ms;
        assert!((40..5_000).contains(&idle), "idle_for_ms={idle}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn observation_methods_leave_the_idle_clock_alone() {
        let (_temp, runtime) = runtime();
        tokio::time::sleep(std::time::Duration::from_millis(40)).await;
        call(&runtime, EnvGetIdle::NAME, json!({})).await;
        let cwd = runtime.config().cwd.to_str().unwrap().to_owned();
        let _ = handle_request(
            &runtime,
            &RequestContext::detached(),
            "fs/scan",
            json!({"roots": [{"path": cwd, "maxDepth": 0}]}),
        )
        .await;
        assert!(runtime.idle_report().await.idle_for_ms >= 40);
    }
}
