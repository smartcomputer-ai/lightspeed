use super::*;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentCreateParams {
    /// Stable caller-generated retry identity, unique inside the universe.
    /// Retrying with identical inputs returns the same environment.
    pub request_id: EnvironmentProvisionRequestId,
    /// The id profiles use for the environment. Omit it to have
    /// one allocated. An id already in use is a conflict.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment_id: Option<EnvironmentId>,
    /// The provider to create the environment with; it must be available to
    /// the universe.
    pub provider_id: EnvironmentProviderId,
    /// The provider template to create the environment from.
    pub template_id: EnvironmentTemplateId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub metadata: BTreeMap<String, String>,
    /// Idle policy passed to the provider in place of the template's `idle`.
    /// The provider runs the idle clock; it cannot be changed after create.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle: Option<EnvironmentIdlePolicyView>,
    /// Variables the environment starts with, by name. Like `network`, they
    /// are set when the environment is created; a retry changes neither.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub variables: BTreeMap<String, EnvironmentVariableInput>,
    /// Where its programs may connect to, from their start. If the template
    /// cannot enforce a `restricted` network, the environment becomes
    /// `failed` and nothing runs in it. Omit it for an open one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<EnvironmentNetworkInput>,
    /// Workspaces that are folders on the machine, by workspace id. Commands
    /// wait until each has been complete once.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub workspaces: BTreeMap<String, EnvironmentWorkspaceInput>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentCreateResponse {
    pub environment: EnvironmentView,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentReadParams {
    pub environment_id: EnvironmentId,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentReadResponse {
    pub environment: EnvironmentView,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentAgentListParams {
    pub environment_id: EnvironmentId,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentAgentListResponse {
    /// The agents advertised by the environment's current daemon.
    pub agents: Vec<EnvironmentAgentView>,
    /// The MCP servers installed on the environment, as its current daemon
    /// advertises them. A session offers them to its model through the
    /// `environment` setting of its `mcp` feature.
    #[serde(default)]
    pub mcp_servers: Vec<EnvironmentMcpServerView>,
}

/// An MCP server installed on this environment.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentMcpServerView {
    /// Environment-local name. A session's tools of this server are named
    /// `<name>__<tool>`.
    pub name: String,
    pub display_name: String,
}

/// A configured agent available for external sessions on this environment.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentAgentView {
    /// Environment-local identity accepted by external session creation.
    pub agent_id: String,
    pub display_name: String,
    /// Protocol driver advertised by the daemon, for example `acp`.
    pub driver: String,
}

/// Replace an environment's display name and caller metadata.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentUpdateParams {
    pub environment_id: EnvironmentId,
    /// The new display name; omit to clear it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// The complete new caller metadata; omit or `{}` to clear it.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub metadata: BTreeMap<String, String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentUpdateResponse {
    pub environment: EnvironmentView,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentListParams {
    /// Only provisioned environments of this provider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_id: Option<EnvironmentProviderId>,
    /// Only registered environments admitted by this registration key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registration_key_id: Option<EnvironmentRegistrationKeyId>,
    /// Only environments in this lifecycle state. `closed` lists closed
    /// environments without `includeClosed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<EnvironmentStateView>,
    /// Also list closed environments; they are omitted by default.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub include_closed: bool,
    /// Only environments carrying every listed metadata pair (AND
    /// semantics); the same filter `session/list` accepts.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub metadata: BTreeMap<String, String>,
    /// Most environments per page; omit for 100.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1, max = 500))]
    pub limit: Option<u32>,
    /// Exclusive environment id cursor: a previous page's `nextAfter`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<EnvironmentId>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentListResponse {
    /// Environments in environment id order.
    #[serde(default)]
    pub environments: Vec<EnvironmentView>,
    /// Pass as `after` to read the next page; absent on the last page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_after: Option<EnvironmentId>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentCloseParams {
    pub environment_id: EnvironmentId,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentCloseResponse {
    pub environment: EnvironmentView,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum EnvironmentIngressAccess {
    /// Only members of the owning universe may connect.
    Universe,
    /// Anyone with the URL may connect.
    Public,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentIngressPutParams {
    pub environment_id: EnvironmentId,
    /// Ensure or remove the provider's ingress.
    pub enabled: bool,
    /// Defaults to universe access when enabled. Public access must be explicit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access: Option<EnvironmentIngressAccess>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentIngressPutResponse {
    pub environment: EnvironmentView,
}

/// Power state of a provisioned environment's target.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum EnvironmentPowerStateView {
    Running,
    /// Execution frozen with RAM resident; resume is near-instant.
    Paused,
    /// Execution state saved to disk; resume restores it.
    Suspended,
    /// Powered off with disk retained; resume is a fresh boot.
    Stopped,
}

/// Staged idle policy the provider applies. Thresholds are milliseconds of
/// envd-reported idle time (running processes and leftover process
/// groups hold it at zero) and must be non-decreasing in the order pause,
/// suspend, stop, close. Stages whose power state the template does not
/// support are skipped.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EnvironmentIdlePolicyView {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pause_after_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suspend_after_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_after_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub close_after_ms: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentPowerPutParams {
    pub environment_id: EnvironmentId,
    /// Power state to move the target to; one of its template's
    /// `powerStates`.
    pub power: EnvironmentPowerStateView,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentPowerPutResponse {
    pub environment: EnvironmentView,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentExternalCreateParams {
    /// Stable caller-generated retry identity, unique inside the universe.
    pub request_id: EnvironmentProvisionRequestId,
    /// The id profiles use for the environment. Omit it to have
    /// one allocated. An id already in use is a conflict.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment_id: Option<EnvironmentId>,
    /// `ws://`, `wss://` or `unix://` URL of an envd instance reachable from
    /// Lightspeed.
    pub endpoint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub metadata: BTreeMap<String, String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentExternalCreateResponse {
    pub environment: EnvironmentView,
}

/// Declare a fixed machine as an environment before its daemon registers.
/// The first daemon the key admits under `name` becomes this environment and
/// keeps its id; from then on only that daemon's identity reconnects to it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentRegisteredPutParams {
    /// The id profiles use for the environment.
    pub environment_id: EnvironmentId,
    /// The persistent registration key whose daemons may fill it. It cannot
    /// be changed afterwards.
    pub registration_key_id: EnvironmentRegistrationKeyId,
    /// The name the daemon registers under: 1 to 128 bytes without control
    /// characters, unique among the open environments of the key. It cannot
    /// be changed afterwards.
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub metadata: BTreeMap<String, String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentRegisteredPutResponse {
    pub environment: EnvironmentView,
    /// False when the environment was already declared.
    pub created: bool,
}

/// Forget the daemon bound to a declared environment so that another
/// identity may bind to it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentRegisteredReleaseParams {
    pub environment_id: EnvironmentId,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentRegisteredReleaseResponse {
    pub environment: EnvironmentView,
    /// False when no daemon was bound.
    pub released: bool,
}

/// The lifecycle Lightspeed owns. External and registered environments are
/// only ever `open` or `closed`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum EnvironmentStateView {
    /// The provider is creating the target; the environment opens after
    /// Lightspeed's first handshake with its envd.
    Provisioning,
    Open,
    /// The provider is removing the target.
    Closing,
    Closed,
    /// Provisioning or the provider failed; `stateMessage` says why.
    Failed,
}

/// Display status derived from `state` and the latest observation; never
/// stored. Tools that use a paused, suspended or stopped environment wake
/// it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum EnvironmentStatusView {
    Provisioning,
    Ready,
    /// Execution frozen with RAM resident.
    Paused,
    /// Execution state saved to disk.
    Suspended,
    /// Powered off with disk retained.
    Stopped,
    /// Open, but the provider's latest observation is inconclusive.
    Unknown,
    /// Registered, open, and its daemon is not connected.
    Away,
    Closing,
    Closed,
    Failed,
}

/// Why an environment is closing or closed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum EnvironmentCloseReasonView {
    /// Its universe is being deleted.
    UniverseDeleted,
    /// `environments/close`.
    Requested,
    /// Its registration key was revoked with `closeEnvironments`.
    KeyRevoked,
    /// Its ephemeral daemon stayed away longer than the key's disconnect
    /// grace.
    EphemeralGrace,
    /// Its ephemeral daemon said goodbye.
    Departed,
    /// Its persistent daemon stayed away longer than the key's
    /// `offlineCloseAfterMs`.
    OfflineTimeout,
    /// The provider reported the target closed or gone.
    ProviderEnded,
}

/// Lifecycle phase of a provider target, as the provider reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum EnvironmentTargetPhaseView {
    Provisioning,
    Active,
    Closing,
    Closed,
    Failed,
    Unknown,
}

/// What the provider last reported about a provisioned environment's
/// target. Display only: Lightspeed never converges it, and it may be up to
/// a few minutes old.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentObservedTargetView {
    pub phase: EnvironmentTargetPhaseView,
    /// Present only while `phase` is `active`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub power: Option<EnvironmentPowerStateView>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// Folders of the host that the machine sees.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mounts: Vec<EnvironmentMountView>,
    pub observed_at_ms: i64,
}

/// The envd build serving an environment, from its registration or
/// Lightspeed's open handshake.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentDaemonView {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_sha: Option<String>,
    /// Must equal the runtime's.
    pub protocol_version: u32,
    /// Counts additions to that version. It may differ from the runtime's.
    #[serde(default)]
    pub protocol_revision: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum EnvironmentSourceView {
    /// A target a deployment provider created from a template. The provider
    /// owns its power, idle policy and ingress.
    Provisioned {
        provider_id: EnvironmentProviderId,
        template_id: EnvironmentTemplateId,
        /// The provider's handle for the target; absent until the provider
        /// accepted the create.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target_id: Option<EnvironmentTargetId>,
        /// The create-time idle policy, when one replaced the template's.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        idle: Option<EnvironmentIdlePolicyView>,
        /// Absent until the provider first reported the target.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        observed: Option<EnvironmentObservedTargetView>,
        /// Access to the reported ingress endpoint.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ingress_access: Option<EnvironmentIngressAccess>,
        /// The ingress URL the provider last reported, including private routes.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        public_endpoint: Option<String>,
    },
    External {
        /// `ws://`, `wss://` or `unix://` URL Lightspeed dials envd at.
        endpoint: String,
    },
    /// An envd that dials the gateway outbound and is admitted by a
    /// registration key. The key is the environment's group; the daemon id
    /// is derived from the daemon's public key and is its identity.
    Registered {
        registration_key_id: EnvironmentRegistrationKeyId,
        /// Set on a declared environment: the name its daemon registers
        /// under.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        /// Absent while a declared environment has no daemon bound: it is
        /// waiting for its machine, or its machine was released.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        daemon_id: Option<EnvironmentDaemonId>,
        /// The admitting key's identity mode.
        identity_mode: EnvironmentIdentityModeView,
        /// The daemon's control connection is up.
        connected: bool,
        /// When the daemon last connected or disconnected.
        connection_changed_at_ms: i64,
        /// When the gateway last recorded the daemon's control connection:
        /// at connect, at disconnect, and at most every five minutes while
        /// connected.
        last_seen_at_ms: i64,
    },
}

/// What happens to a registered environment while its daemon is
/// disconnected. Policy of the registration key that admitted it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum EnvironmentIdentityModeView {
    /// Stays open: tools wait up to two minutes for the daemon to reconnect.
    /// Closed explicitly, or after the key's `offlineCloseAfterMs`.
    Persistent,
    /// Unusable while disconnected; closed once the daemon has been away
    /// longer than the key's disconnect grace, or at once when it says
    /// goodbye.
    Ephemeral,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum EnvironmentRegistrationKeyStatusView {
    Active,
    Revoked,
    Expired,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentRegistrationKeyView {
    pub registration_key_id: EnvironmentRegistrationKeyId,
    /// The group name shown wherever registered environments are listed.
    pub display_name: String,
    /// First characters of the key's live secret, for identification only.
    pub key_prefix: String,
    pub identity_mode: EnvironmentIdentityModeView,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_active_environments: Option<u32>,
    /// Effective disconnect grace for ephemeral environments.
    pub ephemeral_disconnect_grace_ms: u64,
    /// Persistent keys only: environments whose daemon has been away longer
    /// than this are closed; absent keeps them open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offline_close_after_ms: Option<u64>,
    /// The key admits only daemons whose registration name matches one of
    /// its declared environments.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub declared_only: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_ms: Option<i64>,
    pub status: EnvironmentRegistrationKeyStatusView,
    /// Environments ever admitted by this key, closed included.
    pub registered_environment_count: u64,
    /// Non-closed environments admitted by this key.
    pub active_environment_count: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_registered_at_ms: Option<i64>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revoked_at_ms: Option<i64>,
}

/// A freshly minted registration secret. `Debug` output is redacted so the
/// plaintext cannot leak through derived logging; it is shown once.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(transparent)]
pub struct EnvironmentRegistrationSecretView(pub String);

impl fmt::Debug for EnvironmentRegistrationSecretView {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("EnvironmentRegistrationSecretView(<redacted>)")
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentRegistrationKeyCreateParams {
    /// The key's id within the universe: 1-128 ASCII letters, digits,
    /// underscores, hyphens, dots or colons, starting with a letter or digit.
    /// Omit it to have one allocated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registration_key_id: Option<EnvironmentRegistrationKeyId>,
    /// Group name for the environments this key admits.
    pub display_name: String,
    /// Immutable once the key exists.
    pub identity_mode: EnvironmentIdentityModeView,
    /// Non-closed environments the key may have at once; omit for unlimited.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_active_environments: Option<u32>,
    /// Disconnect grace for ephemeral environments; omit for the default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ephemeral_disconnect_grace_ms: Option<u64>,
    /// Persistent keys only: close environments whose daemon has been away
    /// longer than this; omit to keep them open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offline_close_after_ms: Option<u64>,
    /// Persistent keys only: admit only daemons whose registration name
    /// matches an environment declared under this key.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub declared_only: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_ms: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentRegistrationKeyCreateResponse {
    pub registration_key: EnvironmentRegistrationKeyView,
    /// The plaintext secret, returned only here.
    pub secret: EnvironmentRegistrationSecretView,
}

/// Declare a registration key whose secret the caller supplies: its id, its
/// complete policy and the secret it answers to. An absent policy field is
/// unset.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentRegistrationKeyPutParams {
    pub registration_key_id: EnvironmentRegistrationKeyId,
    /// Group name for the environments this key admits.
    pub display_name: String,
    /// Immutable once the key exists.
    pub identity_mode: EnvironmentIdentityModeView,
    /// Non-closed environments the key may have at once; omit for unlimited.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_active_environments: Option<u32>,
    /// Disconnect grace for ephemeral environments; omit for the default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ephemeral_disconnect_grace_ms: Option<u64>,
    /// Persistent keys only: close environments whose daemon has been away
    /// longer than this; omit to keep them open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offline_close_after_ms: Option<u64>,
    /// Persistent keys only: admit only daemons whose registration name
    /// matches an environment declared under this key.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub declared_only: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_ms: Option<i64>,
    /// The secret daemons register with: `lsrk_` followed by 32 random bytes
    /// encoded as base64url without padding. Generate it with a
    /// cryptographic random source.
    pub secret: EnvironmentRegistrationSecretView,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentRegistrationKeyPutResponse {
    pub registration_key: EnvironmentRegistrationKeyView,
    /// False when the key already existed.
    pub created: bool,
    /// True when an existing key answered to a different secret, which is
    /// now retired.
    pub secret_replaced: bool,
}

/// The complete editable policy of a registration key; an absent field is
/// unset. The identity mode is immutable.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentRegistrationKeyUpdateParams {
    pub registration_key_id: EnvironmentRegistrationKeyId,
    /// Group name for the environments this key admits.
    pub display_name: String,
    /// Non-closed environments the key may have at once; omit for unlimited.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_active_environments: Option<u32>,
    /// Disconnect grace for ephemeral environments; omit for the default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ephemeral_disconnect_grace_ms: Option<u64>,
    /// Persistent keys only: close environments whose daemon has been away
    /// longer than this; omit to keep them open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offline_close_after_ms: Option<u64>,
    /// Persistent keys only: admit only daemons whose registration name
    /// matches an environment declared under this key.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub declared_only: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_ms: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentRegistrationKeyUpdateResponse {
    pub registration_key: EnvironmentRegistrationKeyView,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentRegistrationKeyRotateParams {
    pub registration_key_id: EnvironmentRegistrationKeyId,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentRegistrationKeyRotateResponse {
    pub registration_key: EnvironmentRegistrationKeyView,
    /// The new plaintext secret, returned only here.
    pub secret: EnvironmentRegistrationSecretView,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentRegistrationKeyReadParams {
    pub registration_key_id: EnvironmentRegistrationKeyId,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentRegistrationKeyReadResponse {
    pub registration_key: EnvironmentRegistrationKeyView,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentRegistrationKeyListParams {}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentRegistrationKeyListResponse {
    #[serde(default)]
    pub registration_keys: Vec<EnvironmentRegistrationKeyView>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentRegistrationKeyRevokeParams {
    pub registration_key_id: EnvironmentRegistrationKeyId,
    /// Also close every non-closed environment the key admitted.
    #[serde(default)]
    pub close_environments: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentRegistrationKeyRevokeResponse {
    pub registration_key: EnvironmentRegistrationKeyView,
    /// Environments closed by this call.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub closed_environment_ids: Vec<EnvironmentId>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentView {
    pub environment_id: EnvironmentId,
    /// The caller's retry identity; absent for registered environments.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<EnvironmentProvisionRequestId>,
    pub source: EnvironmentSourceView,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    pub state: EnvironmentStateView,
    pub status: EnvironmentStatusView,
    /// Why the environment failed, or what provisioning or closing is
    /// waiting on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_message: Option<String>,
    /// Present exactly while `state` is `closing` or `closed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub close_reason: Option<EnvironmentCloseReasonView>,
    /// When `state` last changed.
    pub state_changed_at_ms: i64,
    /// The envd build serving the environment; absent until known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daemon: Option<EnvironmentDaemonView>,
    /// The operating system of the machine, as its daemon reports it; absent
    /// until known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os: Option<EnvironmentOsView>,
    /// Caller metadata.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub metadata: BTreeMap<String, String>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closed_at_ms: Option<i64>,
}

/// An explicit grant allowing one universe to use a deployment provider.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentProviderBindingView {
    pub provider_id: EnvironmentProviderId,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

/// A universe's bindings, as a deployment administrator lists them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentProviderBindingListResponse {
    pub bindings: Vec<EnvironmentProviderBindingView>,
}

/// A provider this universe may create environments from.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct AvailableEnvironmentProviderView {
    pub provider_id: EnvironmentProviderId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct AvailableEnvironmentProviderListParams {}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct AvailableEnvironmentProviderListResponse {
    pub providers: Vec<AvailableEnvironmentProviderView>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct AvailableEnvironmentProviderReadParams {
    pub provider_id: EnvironmentProviderId,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct AvailableEnvironmentProviderReadResponse {
    pub provider: AvailableEnvironmentProviderView,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentTemplateView {
    pub template_id: EnvironmentTemplateId,
    pub provider_id: EnvironmentProviderId,
    pub display_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// `environments/ingress/put` can enable public ingress on targets of
    /// this template.
    pub public_ingress: bool,
    /// What the network rules of this template's machines can express;
    /// absent if its provider cannot enforce a restricted network.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<EnvironmentNetworkSupportView>,
    pub deprecated: bool,
    /// Compute targets of this template get; absent when the provider does
    /// not fix it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resources: Option<EnvironmentTemplateResourcesView>,
    /// Power states `environments/power/put` can move targets of this
    /// template to; empty without power control.
    pub power_states: Vec<EnvironmentPowerStateView>,
    /// Idle policy targets get when `environments/create` names none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle: Option<EnvironmentIdlePolicyView>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub metadata: BTreeMap<String, String>,
}

/// A template's compute, in provider-neutral units. Each field is absent
/// when the provider does not fix it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentTemplateResourcesView {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vcpus: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_bytes: Option<u64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentTemplateListParams {
    /// Only this provider's templates; omit for every provider available to
    /// the universe.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_id: Option<EnvironmentProviderId>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentTemplateListResponse {
    pub templates: Vec<EnvironmentTemplateView>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentTemplateReadParams {
    pub provider_id: EnvironmentProviderId,
    pub template_id: EnvironmentTemplateId,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentTemplateReadResponse {
    pub template: EnvironmentTemplateView,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentVariableView {
    pub environment_id: EnvironmentId,
    pub name: String,
    pub source: EnvironmentVariableSourceView,
    /// How a program gets the value.
    #[serde(rename = "as", default, skip_serializing_if = "is_default_delivery")]
    pub delivery: EnvironmentVariableDeliveryView,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub metadata: BTreeMap<String, String>,
    /// Why commands start without this variable at the moment, such as an
    /// expired credential. Absent if nothing stands in the way.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub problem: Option<String>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

/// Where the content of a variable comes from.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum EnvironmentVariableSourceView {
    /// A plain setting. Everyone who can read the environment can read it,
    /// so it is no place for a secret.
    Value { value: String },
    /// A credential. It must be retrievable: its value is handed to the
    /// commands of the machine, which is exactly what a brokered credential
    /// promises never to do.
    Credential {
        credential_id: String,
        /// The vault that holds the credential: a shared vault's id or
        /// handle, or the universe's id for its own vault. Omit it to have
        /// the credential looked up through the universe's vaults when the
        /// variable is set. Reads return the vault id.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        vault: Option<String>,
    },
    /// The stored API key of a model API key provider. No other provider
    /// kind can be used; this is the one source whose plain value reaches a
    /// machine without a retrievable credential. The provider must allow it
    /// (`bindable`).
    ProviderKey {
        provider_id: String,
        /// The vault that holds the provider: a shared vault's id or
        /// handle, or the universe's id for its own vault. Omit it to have
        /// the provider looked up through the universe's vaults when the
        /// variable is set. Reads return the vault id.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        vault: Option<String>,
    },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum EnvironmentVariableDeliveryView {
    /// The variable holds the value.
    #[default]
    Value,
    /// The variable holds the path of a private file with the value, for
    /// programs that want a file, such as a certificate or an SSH key. The
    /// path stays the same when the value changes. The environment's daemon
    /// must support it.
    File,
}

fn is_default_delivery(delivery: &EnvironmentVariableDeliveryView) -> bool {
    *delivery == EnvironmentVariableDeliveryView::Value
}

/// One variable to set. It replaces the variable of that name as a whole.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentVariableInput {
    pub source: EnvironmentVariableSourceView,
    /// How a program gets the value; omit it for the value itself.
    #[serde(rename = "as", default, skip_serializing_if = "is_default_delivery")]
    pub delivery: EnvironmentVariableDeliveryView,
    /// What the variable is for, in at most 1,000 bytes. People see it, and
    /// so does an agent that may run commands on the machine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Caller metadata, for whoever wrote the variable.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub metadata: BTreeMap<String, String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentVariablePutParams {
    pub environment_id: EnvironmentId,
    /// The variables to set, by name. Either all of them are set or none.
    /// Variables that are not named stay as they are.
    pub variables: BTreeMap<String, EnvironmentVariableInput>,
    /// Refuse the request as a conflict if one of the names exists already.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub create_only: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentVariablePutResponse {
    /// The variables as stored, in name order.
    pub variables: Vec<EnvironmentVariableView>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentVariableListParams {
    pub environment_id: EnvironmentId,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentVariableListResponse {
    /// In name order.
    pub variables: Vec<EnvironmentVariableView>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentVariableDeleteParams {
    pub environment_id: EnvironmentId,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentVariableDeleteResponse {
    pub variable: EnvironmentVariableView,
}

/// Which changes a connected workspace takes over.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum EnvironmentWorkspaceAccess {
    /// Changes of the workspace go to the machine. A file that is changed there
    /// gets its content back, and files that exist only there are left alone.
    Read,
    /// Changes on the machine also go to the workspace, and from there to every
    /// other machine that has it.
    Edit,
}

/// From which size on new files on the machine are held back, until somebody
/// excludes them with a pattern or lets them through.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentWorkspaceLimitsInput {
    /// New files below one folder, 5,000 unless given and at most 100,000.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_new_files: Option<u32>,
    /// New bytes below one folder, 2 GiB unless given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_new_bytes: Option<u64>,
    /// Size of one file, 1 GiB unless given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_file_bytes: Option<u64>,
}

/// One workspace to connect. For one that is connected already, it replaces the
/// settings as a whole, and only the path cannot change.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentWorkspaceInput {
    /// Changing it from `edit` to `read` syncs a last time first. If that is not
    /// possible, for example because the machine is asleep, the call fails and
    /// nothing is changed. What a program writes on the machine in that very moment
    /// can be undone.
    pub access: EnvironmentWorkspaceAccess,
    /// Where the folder is: an absolute path, or one below the directory that
    /// commands start in. It has to be empty or new. Omit it for a folder with the
    /// name of the workspace, or to keep the one it has.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// What the folder is for, in at most 1,000 bytes. People see it, and so does
    /// an agent that may use the machine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// What stays on the machine, in the syntax of a `.gitignore`. `!pattern`
    /// brings something back that would stay. Only files that the workspace does
    /// not have yet can stay behind.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub patterns: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limits: Option<EnvironmentWorkspaceLimitsInput>,
    /// Caller metadata, for whoever connected the workspace.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub metadata: BTreeMap<String, String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentWorkspacePutParams {
    pub environment_id: EnvironmentId,
    /// The workspaces to connect, by workspace id. Either all of them are written
    /// or none. Connections that are not named stay as they are.
    pub workspaces: BTreeMap<String, EnvironmentWorkspaceInput>,
    /// Refuse the request as a conflict if one of them is connected already.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub create_only: bool,
    /// Switch from `edit` to `read` without a last sync, also while the machine is
    /// away, cannot save everything, or is being disconnected. From then on, nothing that was changed on the
    /// machine gets into the workspace. When the machine is back, its versions of the
    /// workspace's files are replaced and kept as an earlier revision, and its other
    /// files stay in the folder.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub force: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentWorkspacePutResponse {
    /// The connections as stored, in the order of the workspace ids.
    pub workspaces: Vec<EnvironmentWorkspaceView>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentWorkspaceListParams {
    pub environment_id: EnvironmentId,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentWorkspaceListResponse {
    /// In the order of the workspace ids.
    pub workspaces: Vec<EnvironmentWorkspaceView>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct VfsWorkspaceEnvironmentListParams {
    pub workspace_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct VfsWorkspaceEnvironmentListResponse {
    /// In the order of the environment ids.
    pub connections: Vec<EnvironmentWorkspaceView>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentWorkspaceDeleteParams {
    pub environment_id: EnvironmentId,
    pub workspace_id: String,
    /// Disconnect at once, without a last sync. What was changed on the machine
    /// and has not been synced stays only there.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub force: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentWorkspaceDeleteResponse {
    /// The connection as it was at its end.
    pub workspace: EnvironmentWorkspaceView,
}

/// A workspace that is a folder on the machine.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentWorkspaceView {
    pub environment_id: EnvironmentId,
    pub workspace_id: String,
    pub access: EnvironmentWorkspaceAccess,
    /// As it was asked for: absolute, or below the directory that commands
    /// start in.
    pub path: String,
    /// Where the folder is on the machine, once the machine has said so.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub patterns: Vec<String>,
    pub limits: EnvironmentWorkspaceLimitsView,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub metadata: BTreeMap<String, String>,
    pub sync: EnvironmentWorkspaceSyncView,
    /// It is being disconnected, after a last sync.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub disconnecting: bool,
    /// The machine may have changes from before `edit` became `read`. They are in no
    /// revision until the first complete sync since, which keeps those that it replaces.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub awaits_earlier_changes: bool,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentWorkspaceLimitsView {
    pub max_new_files: u32,
    pub max_new_bytes: u64,
    pub max_file_bytes: u64,
}

/// How far the two sides are the same.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentWorkspaceSyncView {
    pub status: EnvironmentWorkspaceSyncStatus,
    /// Why it waits or has stopped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// Since when it has this status.
    pub since_ms: i64,
    /// The revision of the workspace that the folder has. Absent until the folder
    /// was complete once, and while a new disk is filled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<u64>,
    /// When the last sync finished.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub synced_at_ms: Option<i64>,
    /// What stays on the machine only.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub left_behind: Vec<EnvironmentWorkspaceLeftBehindView>,
    /// Files of the workspace that the machine could not take. Lightspeed tries
    /// them again.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub refused: Vec<EnvironmentWorkspaceRefusedView>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum EnvironmentWorkspaceSyncStatus {
    /// A sync is under way, or starts as soon as the machine is there.
    Syncing,
    UpToDate,
    /// The machine sleeps or is away, or something failed that may work later.
    /// Nobody has to do anything.
    Waiting,
    /// It cannot go on until somebody changes something; `message` says what.
    Stopped,
}

/// A file or a whole folder that stays on the machine only.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentWorkspaceLeftBehindView {
    /// Relative to the folder.
    pub path: String,
    pub reason: EnvironmentWorkspaceLeftBehindReason,
    /// Files below it, or 1.
    pub files: u32,
    /// There are more files than were counted.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub files_truncated: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum EnvironmentWorkspaceLeftBehindReason {
    /// Generated by a program: `.git`, `node_modules`, `__pycache__`, Python
    /// environments, and folders that are marked as a cache.
    Generated,
    /// Excluded by `.gitignore`, `.lightspeedignore` or the patterns of the
    /// connection.
    Ignored,
    /// More new files or bytes than the limits allow.
    TooManyNew,
    /// Larger than the limit for one file.
    TooLarge,
    /// Rewritten again and again. It is sent less often.
    ChangesTooOften,
    /// A link, a device or the like.
    NotAFile,
    /// It has a name that a workspace cannot hold.
    UnsupportedName,
    /// The daemon may not read it, or a program holds it.
    Unreadable,
    /// A file of the workspace that this machine cannot store, such as two names
    /// that differ only in upper and lower case.
    NotStorable,
    /// A reason that this version of Lightspeed does not know.
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentWorkspaceRefusedView {
    /// Relative to the folder.
    pub path: String,
    pub message: String,
}

/// Where the programs of an environment may connect to. Outgoing connections
/// only.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentNetworkView {
    pub environment_id: EnvironmentId,
    pub access: EnvironmentNetworkAccessView,
    /// In name order.
    pub destinations: Vec<EnvironmentDestinationView>,
    /// Goes up with every change.
    pub revision: u64,
    /// Whether the restriction is in place. Present exactly while `access`
    /// is `restricted`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enforcement: Option<EnvironmentNetworkEnforcementView>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum EnvironmentNetworkAccessView {
    /// Lightspeed blocks nothing. The destinations then only say what the
    /// machine is meant to reach.
    #[default]
    Open,
    /// The machine may reach its destinations and nothing else. Without
    /// destinations, it reaches nothing.
    Restricted,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "status",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum EnvironmentNetworkEnforcementView {
    /// Nothing enforces the restriction: the machine was connected by
    /// someone, or its provider cannot do it.
    NotEnforced { message: String },
    /// The provider has not applied the latest change yet. Lightspeed keeps
    /// trying. Until then, the rules from before it are in place.
    Pending {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
    },
    /// The provider reports the latest change as applied. A destination can
    /// still be `blocked`.
    Enforced {},
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentDestinationView {
    pub name: String,
    pub host: String,
    pub ports: Vec<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub metadata: BTreeMap<String, String>,
    /// What the provider last reported about this destination; absent when
    /// nothing enforces the network.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<EnvironmentDestinationStateView>,
    /// Why it is blocked, or what is worth knowing if it is not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum EnvironmentDestinationStateView {
    /// The rule is in place. Not a proof that the address answers.
    Active,
    /// Not applied yet, and blocked until then.
    Pending,
    /// Could not be applied, and blocked; `message` says why.
    Blocked,
}

/// One destination to set. It replaces the destination of that name as a
/// whole.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentDestinationInput {
    /// A DNS name, `*.` and a name for everything below it, an IP address,
    /// or a range such as `10.20.0.0/16`. Lowercase, without scheme, port or
    /// path.
    pub host: String,
    /// TCP ports; omit them for 443.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(inner(range(min = 1)))]
    pub ports: Vec<u16>,
    /// What the destination is for, in at most 1,000 bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Caller metadata, for whoever wrote the destination.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub metadata: BTreeMap<String, String>,
}

/// The network a new environment starts with.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentNetworkInput {
    /// Required, so that destinations alone are never mistaken for a
    /// restriction.
    pub access: EnvironmentNetworkAccessView,
    /// The destinations, by name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub destinations: BTreeMap<String, EnvironmentDestinationInput>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentNetworkReadParams {
    pub environment_id: EnvironmentId,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentNetworkReadResponse {
    pub network: EnvironmentNetworkView,
}

/// Changes to an environment's network. All of them are applied or none, as
/// one revision. Whatever is not named stays as it is.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentNetworkUpdateParams {
    pub environment_id: EnvironmentId,
    /// Omit it to keep the current access.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access: Option<EnvironmentNetworkAccessView>,
    /// Destinations to set, by name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub destinations: BTreeMap<String, EnvironmentDestinationInput>,
    /// Names of destinations to remove. Each must exist.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remove_destinations: Vec<String>,
    /// Refuse the request as a conflict if one of the destinations to set
    /// exists already.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub create_only: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentNetworkUpdateResponse {
    pub network: EnvironmentNetworkView,
}

/// What the network rules of a template's machines can express.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum EnvironmentNetworkSupportView {
    /// Addresses and ranges. A destination given by name stays blocked.
    Addresses,
    /// Addresses, ranges and names.
    Names,
}

/// A folder of the host that a machine sees.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentMountView {
    pub guest_path: String,
    pub access: EnvironmentMountAccessView,
    /// The provider's name for the shared folder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub share: Option<String>,
    /// Where the folder is on the host, if the provider tells.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_path: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum EnvironmentMountAccessView {
    ReadOnly,
    ReadWrite,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum EnvironmentOsView {
    Linux,
    Macos,
    Windows,
    Other,
}

/// Longest `waitMs` of a start or read of a command.
pub const MAX_COMMAND_WAIT_MS: u64 = 30_000;

fn wakes() -> bool {
    true
}

/// Run one command on an environment, without a session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EnvironmentCommandStartParams {
    pub environment_id: EnvironmentId,
    /// Chosen by the caller, for this command alone: 1 to 120 letters, digits,
    /// `_`, `-`, `.` or `:`, with a letter or digit first. Whoever repeats a
    /// start with the same ID and command gets the command that is already
    /// there. Another command under the ID is a conflict.
    #[schemars(length(min = 1, max = 120))]
    pub command_id: String,
    /// The program and its arguments. No shell reads them.
    #[schemars(length(min = 1))]
    pub argv: Vec<String>,
    /// Absolute directory on the machine; absent uses the daemon's default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// Counts before a variable of the environment with the same name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// Everything the command can read from its standard input.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stdin: Option<String>,
    /// Stop the command after this time. Absent means no limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    /// Which secrets of the environment the command gets: `all`, `none`, or
    /// their names. Absent means `all`. Plain variables are always there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secrets: Option<EnvironmentCommandSecrets>,
    /// Whether to wake a machine that is asleep. With false, nothing is started
    /// there, and the answer says `unavailable`.
    #[serde(default = "wakes")]
    pub wake: bool,
    /// Wait this long for the end of the command, at most 30 seconds.
    #[serde(default)]
    pub wait_ms: u64,
    /// Most output bytes to return; 65536 by default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_bytes: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum EnvironmentCommandSecrets {
    Set(EnvironmentCommandSecretSet),
    /// Only these. One that cannot be delivered is in `missingVariables`.
    Names(Vec<String>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum EnvironmentCommandSecretSet {
    All,
    None,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EnvironmentCommandReadParams {
    pub environment_id: EnvironmentId,
    pub command_id: String,
    /// Byte offset to read the output from, such as `output.next` of the page
    /// before. Without it and `tailBytes`, the output is read from its beginning.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<u64>,
    /// Read the last bytes of the output instead; excludes `after`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tail_bytes: Option<u64>,
    /// Most output bytes to return; 65536 by default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_bytes: Option<u64>,
    /// Wait this long for the end of the command, at most 30 seconds.
    #[serde(default)]
    pub wait_ms: u64,
    /// Whether to wake a machine that is asleep.
    #[serde(default = "wakes")]
    pub wake: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EnvironmentCommandCancelParams {
    pub environment_id: EnvironmentId,
    pub command_id: String,
    /// End it at once, without a grace period.
    #[serde(default)]
    pub force: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentCommandStartResponse {
    pub command: EnvironmentCommandView,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentCommandReadResponse {
    pub command: EnvironmentCommandView,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentCommandCancelResponse {
    pub command: EnvironmentCommandView,
}

/// A command as its machine knows it now.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentCommandView {
    pub environment_id: EnvironmentId,
    pub command_id: String,
    pub status: EnvironmentCommandStatusView,
    /// How the command ended. Present exactly while `status` is `exited`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit: Option<EnvironmentCommandExitView>,
    /// Set when the command did not end by itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stopped_by: Option<EnvironmentCommandStoppedByView>,
    /// Why there is no result, with `notStarted`, `lost` and `unavailable`;
    /// absent for a reason that has no name here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<EnvironmentCommandReasonView>,
    /// The reason for people.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// Present while `status` is `running` or `exited`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<EnvironmentCommandOutputView>,
    /// The command has ended, and processes that it started go on.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub left_running: bool,
    /// Variables of the environment that this start could not deliver, with the
    /// reason. The command runs without them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing_variables: Vec<EnvironmentMissingVariableView>,
    /// What is worth knowing about the folders of connected workspaces, one
    /// sentence each, such as one that was not up to date at the start.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub workspace_notices: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum EnvironmentCommandStatusView {
    Running,
    /// It has ended, and its changes in connected folders are in their
    /// workspaces, unless `workspaceNotices` says otherwise.
    Exited,
    /// It never ran.
    NotStarted,
    /// It was started, and nobody can say how it ended. Never a success.
    Lost,
    /// The machine cannot be asked now. A start has started nothing.
    Unavailable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum EnvironmentCommandReasonView {
    /// `notStarted`: there is no such program on the machine.
    CommandNotFound,
    /// `notStarted`: the system refuses to run the program.
    NotExecutable,
    /// `notStarted`: `cwd` does not exist or is not a directory.
    WorkingDirectory,
    /// `lost`: the machine did not keep the result any longer.
    Expired,
    /// `lost`: the daemon was restarted since the start.
    DaemonRestarted,
    /// `unavailable`: the machine is asleep, and `wake` was false.
    Asleep,
    /// `unavailable`: the machine is not connected.
    Away,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum EnvironmentCommandExitView {
    Code {
        code: i32,
    },
    /// Ended by this signal, named like `SIGSEGV`.
    Signal {
        signal: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        core_dumped: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum EnvironmentCommandStoppedByView {
    /// `timeoutMs` was over.
    Timeout,
    /// A cancel.
    Cancel,
    /// A cancel with `force`.
    ForcedCancel,
}

/// A page of what the command has written so far.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentCommandOutputView {
    /// In the order of their offsets.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub chunks: Vec<EnvironmentCommandOutputChunkView>,
    /// Where to read on: pass it as `after`.
    pub next: u64,
    /// Bytes written so far. The page has everything if it equals `next`.
    pub end: u64,
    /// Output between the start of the page and `next` that the machine did
    /// not keep.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gaps: Vec<EnvironmentCommandOutputGapView>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentCommandOutputChunkView {
    /// Offset of the first byte in the whole output, both streams together.
    pub offset: u64,
    pub stream: EnvironmentCommandOutputStreamView,
    pub data_base64: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum EnvironmentCommandOutputStreamView {
    Stdout,
    Stderr,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentCommandOutputGapView {
    pub offset: u64,
    pub omitted_bytes: u64,
}

/// A variable that a command was started without, and why.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentMissingVariableView {
    pub name: String,
    pub reason: String,
}
