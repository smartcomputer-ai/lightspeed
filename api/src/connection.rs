use super::*;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ConnectionParams {}

/// How the direct runtime connection authenticated. All runtime tokens have
/// full authority; permissions belong to the external gate.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct CallerAccess {
    /// True only for explicitly unauthenticated local development access.
    pub single: bool,
    /// Configured token name, absent for unauthenticated access.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_name: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ServerInfo {
    pub name: String,
    /// Release version with the git commit as SemVer build metadata, for
    /// example `0.1.0+2093b949…`.
    pub version: String,
    /// Full git commit this server was built from.
    pub git_sha: String,
    pub environment_protocols: EnvironmentProtocols,
}

/// What this server needs from the environments it works with. Their version and
/// commit do not matter, only that they speak exactly these protocols.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentProtocols {
    /// Spoken with a daemon (`lightspeed-envd`): the data plane and the
    /// registration channel.
    pub daemon: u32,
    /// Spoken with a provider that creates machines: the control plane.
    pub provider: u32,
}
