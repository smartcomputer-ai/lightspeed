//! Stable operation IDs.
//!
//! These opaque identifiers remain stable when HTTP methods or resource paths
//! change. The operation catalog associates each ID with its route, input and
//! response types, scope, and policy metadata; clients must use that metadata
//! instead of inferring addressing rules from an ID's spelling.

// ── Connection discovery ──────────────────────────────────────────────────────

pub const METHOD_INITIALIZE: &str = "initialize";

// ── Sessions: lifecycle ─────────────────────────────────────────────────────

pub const METHOD_SESSION_START: &str = "session/start";
pub const METHOD_SESSION_READ: &str = "session/read";
pub const METHOD_SESSION_LIST: &str = "session/list";
pub const METHOD_SESSION_CONFIG_PUT: &str = "session/config/put";
pub const METHOD_SESSION_ENVIRONMENT_PUT: &str = "session/environment/put";
pub const METHOD_SESSION_EXTERNAL_START: &str = "session/external/start";
pub const METHOD_SESSION_EXTERNAL_READ: &str = "session/external/read";
pub const METHOD_SESSION_EXTERNAL_PUT: &str = "session/external/put";
pub const METHOD_SESSION_RENAME: &str = "session/rename";
pub const METHOD_SESSION_METADATA_PUT: &str = "session/metadata/put";
pub const METHOD_SESSION_RETENTION_PUT: &str = "session/retention/put";
pub const METHOD_SESSION_RESTART: &str = "session/restart";
pub const METHOD_SESSION_CLOSE: &str = "session/close";
pub const METHOD_SESSION_DELETE: &str = "session/delete";
pub const METHOD_SESSION_SHARE: &str = "session/share";
pub const METHOD_SESSION_UNSHARE: &str = "session/unshare";

// ── Sessions: facets (event log, tools, context, runs) ─────────────────────

pub const METHOD_SESSION_EVENTS_FOLLOW: &str = "session/events/follow";
pub const METHOD_SESSION_EVENTS_READ: &str = "session/events/read";
pub const METHOD_SESSION_CONTEXT_APPEND: &str = "session/context/append";
pub const METHOD_SESSION_CONTEXT_REMOVE: &str = "session/context/remove";
pub const METHOD_SESSION_CONTEXT_REPLACE: &str = "session/context/replace";
pub const METHOD_SESSION_CONTEXT_COMPACT: &str = "session/context/compact";
pub const METHOD_SESSION_RUNS_START: &str = "session/runs/start";
pub const METHOD_SESSION_RUNS_LIST: &str = "session/runs/list";
pub const METHOD_SESSION_RUNS_READ: &str = "session/runs/read";
pub const METHOD_SESSION_RUNS_CANCEL: &str = "session/runs/cancel";
pub const METHOD_SESSION_INTERACTIONS_RESPOND: &str = "session/interactions/respond";
pub const METHOD_SESSION_RUNS_STEER: &str = "session/runs/steer";

// ── Sessions: prompt and skill state ────────────────────────────────────────

pub const METHOD_SESSION_SKILLS_LIST: &str = "session/skills/list";

// ── Environments ────────────────────────────────────────────────────────────

pub const METHOD_ENVIRONMENTS_VARIABLES_PUT: &str = "environments/variables/put";
pub const METHOD_ENVIRONMENTS_VARIABLES_LIST: &str = "environments/variables/list";
pub const METHOD_ENVIRONMENTS_VARIABLES_DELETE: &str = "environments/variables/delete";
pub const METHOD_ENVIRONMENTS_WORKSPACES_PUT: &str = "environments/workspaces/put";
pub const METHOD_ENVIRONMENTS_WORKSPACES_LIST: &str = "environments/workspaces/list";
pub const METHOD_ENVIRONMENTS_WORKSPACES_DELETE: &str = "environments/workspaces/delete";
pub const METHOD_ENVIRONMENTS_NETWORK_READ: &str = "environments/network/read";
pub const METHOD_ENVIRONMENTS_NETWORK_UPDATE: &str = "environments/network/update";

// ── Universe: agent profile catalog ─────────────────────────────────────────

// ── Universe: direct provider model discovery ───────────────────────────────

pub const METHOD_MODELS_DEFAULTS_READ: &str = "models/defaults/read";
pub const METHOD_MODELS_DEFAULTS_PUT: &str = "models/defaults/put";
pub const METHOD_MODELS_LIST: &str = "models/list";
pub const METHOD_MODELS_CALL: &str = "models/call";
pub const METHOD_MODELS_READ: &str = "models/read";

pub const METHOD_PROFILES_CREATE: &str = "profiles/create";
pub const METHOD_PROFILES_READ: &str = "profiles/read";
pub const METHOD_PROFILES_LIST: &str = "profiles/list";
pub const METHOD_PROFILES_PUT: &str = "profiles/put";
pub const METHOD_PROFILES_DELETE: &str = "profiles/delete";
pub const METHOD_PROFILES_REVISIONS_LIST: &str = "profiles/revisions/list";

// ── Universe: content-addressed storage and VFS ─────────────────────────────

pub const METHOD_BLOBS_UPLOAD: &str = "blobs/upload";
pub const METHOD_BLOBS_PUT: &str = "blobs/put";
pub const METHOD_BLOBS_READ: &str = "blobs/read";
pub const METHOD_BLOBS_HAS: &str = "blobs/has";
pub const METHOD_BLOBS_COMPOSE: &str = "blobs/compose";
pub const METHOD_VFS_SNAPSHOTS_COMMIT: &str = "vfs/snapshots/commit";
pub const METHOD_VFS_SNAPSHOTS_READ: &str = "vfs/snapshots/read";
pub const METHOD_VFS_WORKSPACES_CREATE: &str = "vfs/workspaces/create";
pub const METHOD_VFS_WORKSPACES_READ: &str = "vfs/workspaces/read";
pub const METHOD_VFS_WORKSPACES_FILES_READ: &str = "vfs/workspaces/files/read";
pub const METHOD_VFS_WORKSPACES_FILES_UPDATE: &str = "vfs/workspaces/files/update";
pub const METHOD_VFS_WORKSPACES_LIST: &str = "vfs/workspaces/list";
pub const METHOD_VFS_WORKSPACES_UPDATE: &str = "vfs/workspaces/update";
pub const METHOD_VFS_WORKSPACES_DELETE: &str = "vfs/workspaces/delete";
pub const METHOD_VFS_WORKSPACES_ENVIRONMENTS_LIST: &str = "vfs/workspaces/environments/list";
pub const METHOD_VFS_WORKSPACES_REVISIONS_LIST: &str = "vfs/workspaces/revisions/list";
pub const METHOD_VFS_WORKSPACES_REVISIONS_RESTORE: &str = "vfs/workspaces/revisions/restore";

// ── Universe: MCP server catalog ────────────────────────────────────────────

pub const METHOD_MCP_SERVERS_PUT: &str = "mcp/servers/put";
pub const METHOD_MCP_SERVERS_TOOLS_DISCOVER: &str = "mcp/servers/tools/discover";
pub const METHOD_MCP_SERVERS_READ: &str = "mcp/servers/read";
pub const METHOD_MCP_SERVERS_LIST: &str = "mcp/servers/list";
pub const METHOD_MCP_SERVERS_DELETE: &str = "mcp/servers/delete";

// ── Universe: environments and provider presence ────────────────────────────

pub const METHOD_ENVIRONMENTS_CREATE: &str = "environments/create";
pub const METHOD_ENVIRONMENTS_READ: &str = "environments/read";
pub const METHOD_ENVIRONMENTS_AGENTS_LIST: &str = "environments/agents/list";
pub const METHOD_ENVIRONMENTS_UPDATE: &str = "environments/update";
pub const METHOD_ENVIRONMENTS_LIST: &str = "environments/list";
pub const METHOD_ENVIRONMENTS_CLOSE: &str = "environments/close";
pub const METHOD_ENVIRONMENTS_EXTERNAL_CREATE: &str = "environments/external/create";
pub const METHOD_ENVIRONMENTS_REGISTERED_PUT: &str = "environments/registered/put";
pub const METHOD_ENVIRONMENTS_REGISTERED_RELEASE: &str = "environments/registered/release";
pub const METHOD_ENVIRONMENTS_INGRESS_PUT: &str = "environments/ingress/put";
pub const METHOD_ENVIRONMENTS_POWER_PUT: &str = "environments/power/put";
pub const METHOD_ENVIRONMENTS_COMMANDS_START: &str = "environments/commands/start";
pub const METHOD_ENVIRONMENTS_COMMANDS_READ: &str = "environments/commands/read";
pub const METHOD_ENVIRONMENTS_COMMANDS_CANCEL: &str = "environments/commands/cancel";
pub const METHOD_ENVIRONMENTS_PROVIDERS_LIST: &str = "environments/providers/list";
pub const METHOD_ENVIRONMENTS_PROVIDERS_READ: &str = "environments/providers/read";
pub const METHOD_ENVIRONMENTS_TEMPLATES_LIST: &str = "environments/templates/list";
pub const METHOD_ENVIRONMENTS_TEMPLATES_READ: &str = "environments/templates/read";
pub const METHOD_ENVIRONMENTS_REGISTRATION_KEYS_CREATE: &str =
    "environments/registration-keys/create";
pub const METHOD_ENVIRONMENTS_REGISTRATION_KEYS_PUT: &str = "environments/registration-keys/put";
pub const METHOD_ENVIRONMENTS_REGISTRATION_KEYS_READ: &str = "environments/registration-keys/read";
pub const METHOD_ENVIRONMENTS_REGISTRATION_KEYS_LIST: &str = "environments/registration-keys/list";
pub const METHOD_ENVIRONMENTS_REGISTRATION_KEYS_UPDATE: &str =
    "environments/registration-keys/update";
pub const METHOD_ENVIRONMENTS_REGISTRATION_KEYS_ROTATE: &str =
    "environments/registration-keys/rotate";
pub const METHOD_ENVIRONMENTS_REGISTRATION_KEYS_REVOKE: &str =
    "environments/registration-keys/revoke";

// ── Universe: vaults and leases ─────────────────────────────────────────────

pub const METHOD_VAULTS_LIST: &str = "vaults/list";
pub const METHOD_CREDENTIALS_LEASE: &str = "credentials/lease";

// ── Universe: bots ──────────────────────────────────────────────────────────

pub const METHOD_BOTS_CREATE: &str = "bots/create";
pub const METHOD_BOTS_PUT: &str = "bots/put";
pub const METHOD_BOTS_READ: &str = "bots/read";
pub const METHOD_BOTS_LIST: &str = "bots/list";
pub const METHOD_BOTS_CLOSE: &str = "bots/close";
pub const METHOD_BOTS_DELETE: &str = "bots/delete";
pub const METHOD_BOTS_STATE_READ: &str = "bots/state/read";
pub const METHOD_BOTS_SESSIONS_ROTATE: &str = "bots/sessions/rotate";
pub const METHOD_BOTS_TRIGGERS_PUT: &str = "bots/triggers/put";
pub const METHOD_BOTS_TRIGGERS_READ: &str = "bots/triggers/read";
pub const METHOD_BOTS_TRIGGERS_LIST: &str = "bots/triggers/list";
pub const METHOD_BOTS_TRIGGERS_SECRETS_READ: &str = "bots/triggers/secrets/read";
pub const METHOD_BOTS_TRIGGERS_DELETE: &str = "bots/triggers/delete";
pub const METHOD_BOTS_EVENTS_ADMIT: &str = "bots/events/admit";
pub const METHOD_BOTS_EVENTS_REPLAY: &str = "bots/events/replay";
pub const METHOD_BOTS_EVENTS_LIST: &str = "bots/events/list";
pub const METHOD_BOTS_EVENTS_READ: &str = "bots/events/read";
pub const METHOD_BOTS_FILTERS_TEST: &str = "bots/filters/test";

// ── Notifications ───────────────────────────────────────────────────────────

// ── Transcriptions ───────────────────────────────────────────────────────────

pub const METHOD_TRANSCRIPTIONS_START: &str = "transcriptions/start";
pub const METHOD_TRANSCRIPTIONS_READ: &str = "transcriptions/read";
pub const METHOD_TRANSCRIPTIONS_CANCEL: &str = "transcriptions/cancel";

/// Prefix of every environment registration key secret.
pub const REGISTRATION_KEY_SECRET_PREFIX: &str = "lsrk_";
/// Random bytes in a key secret. After its prefix a secret is these bytes
/// encoded as base64url without padding, whether the runtime generated it or
/// a caller supplied it.
pub const KEY_SECRET_RANDOM_BYTES: usize = 32;

pub const METHOD_UNIVERSE_WATCH: &str = "universe/watch";
