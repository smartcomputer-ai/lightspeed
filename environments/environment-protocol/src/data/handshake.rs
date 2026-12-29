//! Data-plane `initialize`.
//!
//! `initialize` is the first request on every data connection; any other
//! method before it is `notInitialized`, and a second `initialize` is
//! `invalidRequest`. A `protocolVersion` other than
//! [`ENVD_PROTOCOL_VERSION`](crate::ENVD_PROTOCOL_VERSION) is
//! `versionMismatch`. The connection stays open after all three.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use crate::{
    data::platform::{
        InterruptCapabilities, OperatingSystem, PlatformError, PlatformFacts, ProcessTree,
        TerminationMode,
    },
    data::server::{ServerCapabilities, ServerLimits},
    handshake::{ImplementationInfo, Plane},
    ids::DaemonInstanceId,
    paths::EnvironmentPath,
    serde_util::is_false,
};

/// `initialize` params on the data plane.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct InitializeParams {
    /// The client's `ENVD_PROTOCOL_VERSION`.
    pub protocol_version: u32,
    /// The client's `ENVD_PROTOCOL_REVISION`; never compared.
    #[serde(default)]
    pub protocol_revision: u32,
    pub client_info: ImplementationInfo,
}

/// `initialize` response on the data plane.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct InitializeResponse {
    pub protocol_version: u32,
    /// The daemon's `ENVD_PROTOCOL_REVISION`; never compared.
    #[serde(default)]
    pub protocol_revision: u32,
    /// Always `data`.
    pub plane: Plane,
    /// Random per daemon start; a different value than on an earlier
    /// connection means the daemon restarted and the earlier instance's
    /// process handles are gone.
    pub daemon_instance_id: DaemonInstanceId,
    pub server_info: ImplementationInfo,
    /// Observations of the execution environment, independent of the client OS.
    pub platform: PlatformFacts,
    pub capabilities: DataCapabilities,
    pub limits: DataLimits,
    /// The daemon's working directory: the default `cwd` of commands.
    pub default_cwd: EnvironmentPath,
    /// Home directory of the user commands run as, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub home_directory: Option<EnvironmentPath>,
}

impl InitializeResponse {
    /// Validate relationships between observed facts before a client uses them.
    /// Wire decoding alone cannot establish filesystem identity or containment.
    pub fn validate_platform(&self) -> Result<(), PlatformError> {
        self.platform.validate()?;
        let convention = self.platform.path_convention;
        if self.default_cwd.convention() != convention
            || self
                .home_directory
                .as_ref()
                .is_some_and(|home| home.convention() != convention)
        {
            return Err(PlatformError::EnvironmentPathConvention);
        }
        let expected_tree = if self.platform.os == OperatingSystem::Windows {
            ProcessTree::WindowsJobObject
        } else {
            ProcessTree::PosixProcessGroup
        };
        if let Some(process) = &self.capabilities.process
            && (process.tree != expected_tree
                || (process.interrupt.pty && !process.pty)
                || (process.termination == TerminationMode::ImmediateKill
                    && self.limits.process.terminate_grace_ms != 0))
        {
            return Err(PlatformError::Lifecycle);
        }
        match (&self.capabilities.server, &self.limits.server) {
            (Some(server), Some(limits)) => {
                if server.tree != expected_tree
                    || (server.termination == TerminationMode::ImmediateKill
                        && limits.stop_grace_ms != 0)
                {
                    return Err(PlatformError::Lifecycle);
                }
                let mut identities = HashSet::new();
                for descriptor in &server.servers {
                    if !identities.insert((&descriptor.driver, &descriptor.name)) {
                        return Err(PlatformError::DuplicateServer {
                            driver: descriptor.driver.clone(),
                            name: descriptor.name.clone(),
                        });
                    }
                }
                if limits.max_idle_stop_ms == 0 || limits.timed_retention_ms == 0 {
                    return Err(PlatformError::ServerLifetimeLimits);
                }
                // One complete stdout line and the requested diagnostic tail must
                // fit in a page, including their separate base64 padding.
                let base64_bytes = |bytes: u64| bytes.div_ceil(3).saturating_mul(4);
                if limits.max_message_bytes == 0
                    || limits.max_read_entries == 0
                    || limits.max_read_bytes < limits.max_message_bytes
                    || limits.max_unacknowledged_bytes <= limits.max_message_bytes
                    || base64_bytes(limits.max_message_bytes)
                        .saturating_add(base64_bytes(limits.max_stderr_bytes))
                        > crate::limits::MAX_RESULT_BYTES
                {
                    return Err(PlatformError::ServerJournalLimits);
                }
            }
            (None, None) => {}
            _ => return Err(PlatformError::ServerLimitsPresence),
        }
        Ok(())
    }
}

/// Capability families. A present family means its base methods exist; a
/// family's fields are facts that vary per instance. A request to an
/// absent family, or one needing an absent fact, is
/// `capabilityUnavailable`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct DataCapabilities {
    /// `fs/*` (search, glob and scan included).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filesystem: Option<FilesystemCapabilities>,
    /// `process/*`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process: Option<ProcessCapabilities>,
    /// `server/*` and the launch definitions available on this environment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server: Option<ServerCapabilities>,
    /// `folder/*` with `access: read`, and `folders` of a command.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<FolderCapabilities>,
    /// How secrets reach commands and servers besides as the value of a
    /// variable, which every daemon does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secrets: Option<SecretCapabilities>,
}

/// The `folder` family: `folder/*`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct FolderCapabilities {
    /// `access: edit`.
    #[serde(default, skip_serializing_if = "is_false")]
    pub edit: bool,
}

/// Deliveries of a [`SecretVariable`](crate::data::secret::SecretVariable).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct SecretCapabilities {
    /// `as: file` and `as: plainFile`.
    #[serde(default, skip_serializing_if = "is_false")]
    pub file: bool,
    /// `as: hidden`. Only an endpoint outside the machine can keep this
    /// promise: a daemon that runs as the same user as the programs cannot.
    #[serde(default, skip_serializing_if = "is_false")]
    pub hidden: bool,
}

/// The `filesystem` family: `fs/*`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct FilesystemCapabilities {
    /// Methods that change the filesystem are served; false on a daemon
    /// started read-only.
    #[serde(default, skip_serializing_if = "is_false")]
    pub write: bool,
}

/// The `process` family: `process/*`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ProcessCapabilities {
    pub tree: ProcessTree,
    pub interrupt: InterruptCapabilities,
    pub termination: TerminationMode,
    /// `process/start` accepts `pty`.
    #[serde(default, skip_serializing_if = "is_false")]
    pub pty: bool,
}

/// Operational ceilings this daemon enforces. A request above a ceiling is
/// `invalidParams` naming the field and the ceiling; nothing is clamped.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct DataLimits {
    /// Requests in flight per connection before `busy`; at least
    /// [`MIN_CONCURRENT_REQUESTS`](crate::limits::MIN_CONCURRENT_REQUESTS).
    pub max_concurrent_requests: u32,
    /// Largest `waitMs` of `process/start`, `process/read`, `process/wait`
    /// and `server/read`.
    pub max_wait_ms: u64,
    pub process: ProcessLimits,
    /// Present exactly when the daemon advertises the `server` capability.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server: Option<ServerLimits>,
    pub filesystem: FilesystemLimits,
    /// Present exactly when the daemon advertises the `folder` capability.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<FolderCeilings>,
}

/// Ceilings of `folder/*`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct FolderCeilings {
    pub max_folders: u32,
    /// Entries one folder may have in common.
    pub max_entries: u32,
    pub max_file_bytes: u64,
    /// Entries, changes or digests in one message.
    pub max_page_entries: u32,
    /// Content in one message, before its encoding.
    pub max_content_bytes: u64,
    pub max_left_behind: u32,
    pub max_counted_files: u32,
}

/// Ceilings of `process/*`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ProcessLimits {
    /// Largest `maxBytes` of one `process/read` or `process/start`.
    pub max_read_bytes: u64,
    /// Output a process retains; beyond it the oldest delivered bytes are
    /// released (`expired` gaps), then the undelivered middle (`overflow`
    /// gaps).
    pub max_retained_output_bytes: u64,
    /// How long an exited process stays readable after a read first
    /// returned its settled exit with nothing left unread.
    pub retention_after_exit_ms: u64,
    /// How long an exited process whose output was never fully read stays
    /// readable. What a `process/start` answered counts as unread.
    pub unread_retention_ms: u64,
    /// Output retained across all exited processes; beyond it they are
    /// evicted early, those whose output was answered completely first and
    /// then the oldest.
    pub max_exited_retained_bytes: u64,
    /// Grace before forced termination for `terminate` and timeouts; zero
    /// when `capabilities.process.termination` is `immediateKill`.
    pub terminate_grace_ms: u64,
    /// Bytes queued for a process's input before `process/write` accepts
    /// fewer than it was sent.
    pub max_input_queue_bytes: u64,
}

/// Ceilings of `fs/*`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct FilesystemLimits {
    /// Largest `maxBytes` of `fs/readFile`.
    pub max_read_file_bytes: u64,
    /// Largest `data` of one `fs/writeFile`; a larger file is sent in parts.
    pub max_write_file_bytes: u64,
    /// Largest `limit` of `fs/readDirectory`.
    pub max_directory_entries: u32,
    pub search: SearchCeilings,
    pub glob: GlobCeilings,
    pub scan: ScanCeilings,
}

/// Ceilings of `fs/searchText` quotas, field for field.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct SearchCeilings {
    pub max_matches: u32,
    pub max_files: u32,
    pub max_bytes: u64,
    pub max_duration_ms: u64,
    pub max_line_bytes: u32,
}

/// Ceilings of `fs/globFiles` quotas, field for field.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct GlobCeilings {
    pub max_matches: u32,
    pub max_files: u32,
    pub max_duration_ms: u64,
}

/// Ceilings of `fs/scan`: root and pattern counts, then its quotas.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ScanCeilings {
    pub max_roots: u32,
    pub max_patterns: u32,
    pub max_entries: u32,
    pub max_file_bytes: u64,
    pub max_total_bytes: u64,
    pub max_duration_ms: u64,
}
