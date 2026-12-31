use super::*;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum AgentApiErrorKind {
    InvalidRequest,
    NotFound,
    /// This universe was permanently deleted; the error carries its record.
    Gone,
    Conflict,
    /// The request was understood and the caller may make it, but current
    /// state or policy refuses it. Never an authorization decision.
    Rejected,
    /// No valid credential was presented. An authenticated gateway decides
    /// this from the request headers and answers HTTP 401 without reading
    /// the request body.
    Unauthenticated,
    /// The authenticated caller lacks permission for this operation or target.
    Forbidden,
    /// No model was supplied by the request or its profile, and this universe
    /// has no default for the requested use.
    ModelDefaultUnset,
    /// The deployment does not allow this model: it is denied, outside its
    /// provider's allow list or inside its deny list, or, for an agent run,
    /// declares no tool support. `modelRefusal` says which and why.
    ModelNotAllowed,
    /// The model declined to answer a direct call.
    ModelAnswerRefused,
    /// The answer to a direct call was cut off at its length limit. `partialText` has
    /// what arrived.
    ModelAnswerTruncated,
    /// The answer to a direct call doesn't have the form that was asked for.
    ModelAnswerInvalid,
    /// The provider of a directly called model isn't set up, can't be reached or
    /// failed. The same call may work later.
    ModelUnavailable,
    /// The model this run uses is known not to read an attached input type,
    /// such as an image or a PDF. A model whose input types are unknown is not
    /// refused here.
    InputTypeUnsupported,
    /// The session's agent does not support the requested control or input.
    SessionCapabilityUnavailable,
    AudioBlobTooLarge,
    /// The session's agent workflow exists but failed during bootstrap
    /// (rehydration) and cannot serve runs. Distinct from `NotFound` (no
    /// workflow) so clients/bridges treat it as a session recovery problem
    /// rather than an ordinary "answer this message" failure.
    SessionBootstrapFailed,
    /// The session is open and its history is intact, but its workflow execution
    /// has stopped, so nothing can serve it. Nothing restarts it behind the caller:
    /// `session/restart`, or a retried `session/start` with its id, brings it back.
    SessionExecutionStopped,
    /// An external session's agent can no longer load its recorded
    /// conversation, so the session cannot run again. It stays readable and
    /// closable; a new session starts a new conversation.
    ConversationLost,
    /// The environment exists but is not reachable yet: it is still
    /// provisioning, its provider is waking or booting it after a data
    /// route dial, or its registered daemon is reconnecting. Distinct from
    /// `Rejected` so clients retry with backoff instead of failing —
    /// polling and automation callers lean on this for wake-on-use.
    EnvironmentNotReady,
    /// The requested page still exceeds the public serialized response
    /// budget. Callers can retry with a smaller page limit or continuation.
    ResponseTooLarge,
    /// The wait for this command expired while the session may still be holding it,
    /// for example behind a compaction. It can still take effect, so this is not a
    /// failure. Retrying the same request, with the same submission id where it takes
    /// one, is safe.
    OperationPending,
    Internal,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, Error)]
#[error("{kind:?}: {message}")]
#[serde(rename_all = "camelCase")]
pub struct AgentApiError {
    pub kind: AgentApiErrorKind,
    pub message: String,
    /// Present for modelDefaultUnset; clients need not parse the message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_default_slot: Option<ModelDefaultSlot>,
    /// Present for operationPending on a call that took a submission id, including
    /// one the server allocated. Retrying with it cannot land the same work twice.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submission_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deleted_universe: Option<Box<DeletedUniverseView>>,
    /// Present for modelNotAllowed: which model was refused, and why.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_refusal: Option<Box<ModelRefusalView>>,
    /// Present for a conflict of vfs/workspaces/files/update with files that somebody
    /// else changed. Absent if the workspace's revision is another one than expected.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_conflicts: Option<Vec<crate::VfsWorkspaceFileConflict>>,
    /// Present for modelAnswerRefused, modelAnswerTruncated and modelAnswerInvalid if the
    /// model wrote some text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub partial_text: Option<Box<str>>,
}

/// A model the deployment's catalog does not allow for the requested use.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ModelRefusalView {
    pub provider_id: String,
    pub api_kind: String,
    pub model: String,
    pub cause: ModelRefusalCause,
    /// For `denied`, the operator's reason from the catalog, when given; for
    /// `inDenyList`, the deny pattern the model matched.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Why the deployment refuses a model, in the order checked.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum ModelRefusalCause {
    /// The catalog marks the model denied.
    Denied,
    /// The model matches the provider's deny list.
    InDenyList,
    /// The provider has an allow list and the model matches none of it.
    NotInAllowList,
    /// The model declares no tool support, which an agent run needs.
    NoToolSupport,
}

impl AgentApiError {
    pub fn new(kind: AgentApiErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            model_default_slot: None,
            submission_id: None,
            deleted_universe: None,
            model_refusal: None,
            file_conflicts: None,
            partial_text: None,
        }
    }

    pub fn model_default_unset(slot: ModelDefaultSlot) -> Self {
        Self {
            kind: AgentApiErrorKind::ModelDefaultUnset,
            message: format!(
                "no model default is configured for {} in this universe; choose a model or set one with models/defaults/put",
                slot.as_str()
            ),
            model_default_slot: Some(slot),
            submission_id: None,
            deleted_universe: None,
            model_refusal: None,
            file_conflicts: None,
            partial_text: None,
        }
    }

    pub fn model_not_allowed(refusal: ModelRefusalView) -> Self {
        let route = format!("{}/{}", refusal.provider_id, refusal.model);
        let message = match (refusal.cause, refusal.reason.as_deref()) {
            (ModelRefusalCause::Denied, Some(reason)) => {
                format!("model {route} is denied by this deployment: {reason}")
            }
            (ModelRefusalCause::Denied, None) => {
                format!("model {route} is denied by this deployment")
            }
            (ModelRefusalCause::InDenyList, Some(pattern)) => format!(
                "model {route} matches {pattern:?} in the deny list this deployment sets for provider {}",
                refusal.provider_id
            ),
            (ModelRefusalCause::InDenyList, None) => format!(
                "model {route} is in the deny list this deployment sets for provider {}",
                refusal.provider_id
            ),
            (ModelRefusalCause::NotInAllowList, _) => format!(
                "model {route} is not in the allow list this deployment sets for provider {}",
                refusal.provider_id
            ),
            (ModelRefusalCause::NoToolSupport, _) => format!(
                "model {route} does not support tool calling, which agent runs need ({})",
                refusal.api_kind
            ),
        };
        let mut error = Self::new(AgentApiErrorKind::ModelNotAllowed, message);
        error.model_refusal = Some(Box::new(refusal));
        error
    }

    pub fn input_type_unsupported(message: impl Into<String>) -> Self {
        Self::new(AgentApiErrorKind::InputTypeUnsupported, message)
    }

    pub fn invalid_request(message: impl Into<String>) -> Self {
        Self::new(AgentApiErrorKind::InvalidRequest, message)
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(AgentApiErrorKind::NotFound, message)
    }

    pub fn gone(record: DeletedUniverseView) -> Self {
        let mut error = Self::new(AgentApiErrorKind::Gone, "universe was permanently deleted");
        error.deleted_universe = Some(Box::new(record));
        error
    }

    pub fn conflict(message: impl Into<String>) -> Self {
        Self::new(AgentApiErrorKind::Conflict, message)
    }

    pub fn rejected(message: impl Into<String>) -> Self {
        Self::new(AgentApiErrorKind::Rejected, message)
    }

    pub fn unauthenticated() -> Self {
        Self::new(
            AgentApiErrorKind::Unauthenticated,
            "request is not authenticated",
        )
    }

    pub fn forbidden() -> Self {
        Self::new(AgentApiErrorKind::Forbidden, "request is not authorized")
    }

    pub fn audio_blob_too_large(message: impl Into<String>) -> Self {
        Self::new(AgentApiErrorKind::AudioBlobTooLarge, message)
    }

    pub fn session_bootstrap_failed(message: impl Into<String>) -> Self {
        Self::new(AgentApiErrorKind::SessionBootstrapFailed, message)
    }

    pub fn session_execution_stopped(message: impl Into<String>) -> Self {
        Self::new(AgentApiErrorKind::SessionExecutionStopped, message)
    }

    pub fn environment_not_ready(message: impl Into<String>) -> Self {
        Self::new(AgentApiErrorKind::EnvironmentNotReady, message)
    }

    pub fn response_too_large(message: impl Into<String>) -> Self {
        Self::new(AgentApiErrorKind::ResponseTooLarge, message)
    }

    pub fn operation_pending(message: impl Into<String>) -> Self {
        Self::new(AgentApiErrorKind::OperationPending, message)
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(AgentApiErrorKind::Internal, message)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MethodScope {
    Connection,
    Universe,
    Service,
    Deployment,
    /// Addresses one vault, named by the `vault` path parameter: a
    /// universe's own vault by the universe's id, or a shared vault.
    Vault,
}

pub fn is_service_method(method: &str) -> bool {
    matches!(method_access(method), Some(MethodAccess::Service))
}

impl MethodScope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Connection => "connection",
            Self::Universe => "universe",
            Self::Service => "service",
            Self::Deployment => "deployment",
            Self::Vault => "vault",
        }
    }
}

/// One typed operation, including its resource HTTP binding and DTO schemas. The same exported declaration generates this metadata and the
/// runtime's typed handlers, so routes and service bindings cannot drift.
pub struct MethodSpec {
    /// Nonempty for streaming methods; these notifications precede the final response.
    pub notifications: &'static [&'static str],
    pub method: &'static str,
    pub scope: MethodScope,
    pub access: MethodAccess,
    /// Concise operation label suitable for API indexes and generated JSDoc.
    pub summary: &'static str,
    /// Short operational guidance: lifecycle, concurrency, security, and
    /// prerequisite semantics that are not obvious from the parameter schema.
    pub description: &'static str,
    pub params_type: &'static str,
    pub result_type: String,
    pub http: HttpBinding,
    pub register_schemas: fn(&mut schemars::SchemaGenerator) -> MethodSchemas,
}

pub struct MethodSchemas {
    pub params: schemars::Schema,
    pub result: schemars::Schema,
}

macro_rules! stream_notifications {
    () => {
        &[]
    };
    ($value:expr) => {
        $value
    };
}

macro_rules! api_methods {
    ($($method_const:path => $service_fn:ident($params:ty) -> $response:ty =>
        [$summary:expr, $description:expr], $(streaming: $emits:expr,)? access: $access:expr,
        http: ($verb:ident, $path:literal, [$(($parameter:literal, $field:literal)),*], [$($query:literal),*], $transfer:ident, $success:ident)),+ $(,)?) => {
        pub(crate) fn universe_method_access(method: &str) -> Option<MethodAccess> {
            match method {
                $($method_const => Some($access),)+
                _ => None,
            }
        }


        /// One entry per operation in canonical declaration order.
        pub fn method_manifest() -> Vec<MethodSpec> {
            vec![
                $(
                    MethodSpec {
                        method: $method_const,
                        notifications: stream_notifications!($($emits)?),
                        scope: ($access).scope(),
                        access: $access,
                        summary: $summary,
                        description: $description,
                        params_type: crate::http_contract::canonical_type_name::<$params>(),
                        result_type: crate::http_contract::canonical_type_name::<$response>().into(),
                        http: HttpBinding { verb: HttpVerb::$verb, path: $path, path_fields: &[$(HttpPathField { parameter: $parameter, field: $field }),*], query_fields: &[$($query),*], transfer: HttpTransfer::$transfer, success: HttpSuccess::$success },
                        register_schemas: |generator| MethodSchemas {
                            params: generator.subschema_for::<$params>(),
                            result: generator.subschema_for::<$response>(),
                        },
                    },
                )+
            ]
        }
    };
}

/// Invoke a consumer with the canonical typed operations and their HTTP bindings.
#[macro_export]
macro_rules! for_each_universe_operation {
    ($consumer:ident) => {
        $consumer! {
    $crate::METHOD_UNIVERSE_WATCH => watch_universe($crate::UniverseWatchParams) -> () =>
        ["Watch universe list changes", "Requires Accept: text/event-stream. Emits list rows after a short batching window, starting with watch/reset. Refetch on reset and periodically: signals can be lost. Ends after 15 minutes; reconnect to reauthenticate. Includes sub-agents; visibleTo restricts session access as on session/list."], streaming: $crate::WATCH_NOTIFICATIONS, access: $crate::MethodAccess::Universe($crate::UniverseAction::Read),
        http: (GET, "/api/v1/universes/{universe}/events", [], ["kinds", "visibleTo"], Sse, Ok),
    $crate::METHOD_VFS_WORKSPACES_FILES_READ => read_vfs_workspace_file($crate::VfsWorkspaceFileReadParams) -> Vec<u8> =>
        ["Read a workspace file", "Reads bytes at a path in the current workspace head."], access: $crate::MethodAccess::Universe($crate::UniverseAction::Read),
        http: (GET, "/api/v1/universes/{universe}/vfs/workspaces/{workspaceId}/files/content", [("workspaceId", "workspaceId")], ["path"], BinaryDownload, Ok),
    $crate::METHOD_INITIALIZE => initialize($crate::ConnectionParams) -> $crate::ConnectionResponse =>
        ["Inspect the runtime connection", "Returns server identity, HTTP contract revision, token attribution and the default universe when configured. Requires authentication in authenticated mode. Universe selection belongs in resource URLs."], access: $crate::MethodAccess::Connection,
        http: (GET, "/api/v1/connection", [], [], Json, Ok),
    $crate::METHOD_SESSION_START => start_session($crate::SessionStartParams) -> $crate::SessionStartResponse =>
        ["Start a session", "Starts a session of Lightspeed's agent with a profile or a configuration, unshared by default. Explicit metadata and retention override those of the profile. Retrying an ID returns the session and restarts it if stopped and without an integration. If the start fails, a server-allocated ID is closed. For an agent on a machine use session/external/start."], access: $crate::MethodAccess::Universe($crate::UniverseAction::CreateSession),
        http: (POST, "/api/v1/universes/{universe}/sessions", [], [], Json, Ok),
    $crate::METHOD_SESSION_READ => read_session($crate::SessionReadParams) -> $crate::SessionReadResponse =>
        ["Read a session", "Returns stored state plus a bounded newest-first run-summary page, and needs no worker. An open session whose execution has stopped reports executionFailure. Follow nextRunCursor with session/runs/list when hasOlderRuns is true; use session/events/read for the transcript."], access: $crate::MethodAccess::Universe($crate::UniverseAction::Read),
        http: (GET, "/api/v1/universes/{universe}/sessions/{sessionId}", [("sessionId", "sessionId")], ["runLimit"], Json, Ok),
    $crate::METHOD_SESSION_LIST => list_sessions($crate::SessionListParams) -> $crate::SessionListResponse =>
        ["List sessions", "Returns a cursor-paginated summary list ordered by most recent update, optionally narrowed by filters such as visibleTo, which keeps sessions whose root is shared with the universe or was created by that actor. An unknown parameter is refused. Pages may shift while sessions are changing."], access: $crate::MethodAccess::Universe($crate::UniverseAction::Read),
        http: (GET, "/api/v1/universes/{universe}/sessions", [], ["closed", "cursor", "lifecycleControlled", "limit", "metadata", "parent", "subagent", "profileId", "trees", "visibleTo"], Json, Ok),
    $crate::METHOD_SESSION_CONFIG_PUT => put_session_config($crate::SessionConfigPutParams) -> $crate::SessionConfigPutResponse =>
        ["Configure a session", "Gives the session a profile, at one revision or following the latest, or a configuration of its own, and optionally another environment. Allowed at any time; the next run that starts uses it. The model's provider and API kind stay fixed. What doesn't fit is refused and not saved."], access: $crate::MethodAccess::Universe($crate::UniverseAction::ConfigureSession),
        http: (PUT, "/api/v1/universes/{universe}/sessions/{sessionId}/config", [("sessionId", "sessionId")], [], Json, Ok),
    $crate::METHOD_SESSION_ENVIRONMENT_PUT => put_session_environment($crate::SessionEnvironmentPutParams) -> $crate::SessionEnvironmentPutResponse =>
        ["Choose where a session works", "Sets the session's machine, its directory, or both, from the next run that starts. With only a directory, it stays on the machine of its profile. Null removes the choice, so that the profile's counts again. Needs environmentUse in the profile or configuration. The machine may still be starting, asleep or away. Commands on the former machine continue there."], access: $crate::MethodAccess::Universe($crate::UniverseAction::ConfigureSession),
        http: (PUT, "/api/v1/universes/{universe}/sessions/{sessionId}/environment", [("sessionId", "sessionId")], [], Json, Ok),
    $crate::METHOD_SESSION_EXTERNAL_START => start_external_session($crate::ExternalSessionStartParams) -> $crate::SessionStartResponse =>
        ["Start an external session", "Starts a conversation with an agent that is installed on a machine, such as Claude Code or Codex, unshared by default. environments/agents/list names them. Retrying an ID returns the session. Runs, events and everything else work as in other sessions."], access: $crate::MethodAccess::Universe($crate::UniverseAction::CreateSession),
        http: (POST, "/api/v1/universes/{universe}/external-sessions", [], [], Json, Ok),
    $crate::METHOD_SESSION_EXTERNAL_READ => read_external_session($crate::ExternalSessionReadParams) -> $crate::ExternalSessionReadResponse =>
        ["Read an external agent's options", "Returns the options that the agent of the session offers with their current values, and those that were set. May wake the machine. Requires an open external session."], access: $crate::MethodAccess::Universe($crate::UniverseAction::ConfigureSession),
        http: (GET, "/api/v1/universes/{universe}/sessions/{sessionId}/external", [("sessionId", "sessionId")], [], Json, Ok),
    $crate::METHOD_SESSION_EXTERNAL_PUT => put_external_session($crate::ExternalSessionPutParams) -> $crate::ExternalSessionPutResponse =>
        ["Set an external agent's options", "Replaces the options that are set for the agent of an idle external session. Leaving one out releases it, and the agent may keep its current value. The same options leave the revision untouched."], access: $crate::MethodAccess::Universe($crate::UniverseAction::ConfigureSession),
        http: (PUT, "/api/v1/universes/{universe}/sessions/{sessionId}/external", [("sessionId", "sessionId")], [], Json, Ok),
    $crate::METHOD_SESSION_RENAME => rename_session($crate::SessionRenameParams) -> $crate::SessionRenameResponse =>
        ["Rename a session", "Sets the display name, or clears it when displayName is omitted."], access: $crate::MethodAccess::Universe($crate::UniverseAction::ControlSession),
        http: (PUT, "/api/v1/universes/{universe}/sessions/{sessionId}/name", [("sessionId", "sessionId")], [], Json, Ok),
    $crate::METHOD_SESSION_METADATA_PUT => put_session_metadata($crate::SessionMetadataPutParams) -> $crate::SessionMetadataPutResponse =>
        ["Replace session metadata", "Replaces the complete descriptive key/value map (bounded like session/start); an omitted or empty map clears it. Record-only: the event log and updatedAtMs are untouched."], access: $crate::MethodAccess::Universe($crate::UniverseAction::ConfigureSession),
        http: (PUT, "/api/v1/universes/{universe}/sessions/{sessionId}/metadata", [("sessionId", "sessionId")], [], Json, Ok),
    $crate::METHOD_SESSION_RETENTION_PUT => put_session_retention($crate::SessionRetentionPutParams) -> $crate::SessionRetentionPutResponse =>
        ["Replace session retention", "Sets the positive close-relative automatic soft-deletion duration on a retention root, or clears it with null. Delegated children inherit the root policy and cannot override it. Retention does not permanently delete stored history."], access: $crate::MethodAccess::Universe($crate::UniverseAction::SetSessionRetention),
        http: (PUT, "/api/v1/universes/{universe}/sessions/{sessionId}/retention", [("sessionId", "sessionId")], [], Json, Ok),
    $crate::METHOD_SESSION_RESTART => restart_session($crate::SessionRestartParams) -> $crate::SessionRestartResponse =>
        ["Restart a stopped session", "Starts a new workflow execution for an open session whose last one stopped, from its log. A run that was not parked fails, a parked run keeps waiting, and queued runs start afterwards. A running session is left alone. Refused for a closed session and for one with no run history."], access: $crate::MethodAccess::Universe($crate::UniverseAction::ConfigureSession),
        http: (POST, "/api/v1/universes/{universe}/sessions/{sessionId}/restart", [("sessionId", "sessionId")], [], Json, Ok),
    $crate::METHOD_SESSION_CLOSE => close_session($crate::SessionCloseParams) -> $crate::SessionCloseResponse =>
        ["Close a session", "Closes an idle session and detaches its environment bindings. Without force, active work of any kind, including a pending detached promise, rejects the call. Force mode cancels active work, drops queued runs, and can recover a session whose workflow is unavailable."], access: $crate::MethodAccess::Universe($crate::UniverseAction::CloseSession),
        http: (POST, "/api/v1/universes/{universe}/sessions/{sessionId}/close", [("sessionId", "sessionId")], [], Json, Ok),
    $crate::METHOD_SESSION_DELETE => delete_session($crate::SessionDeleteParams) -> $crate::SessionDeleteResponse =>
        ["Delete closed sessions", "Permanently deletes a closed retention-tree leaf, or its closed delegated-child subtree when cascade is true. Set softDelete to true to hide sessions while retaining records and history until a deployment administrator purges them. Prior soft deletion is not required for permanent deletion."], access: $crate::MethodAccess::Universe($crate::UniverseAction::DeleteSession),
        http: (DELETE, "/api/v1/universes/{universe}/sessions/{sessionId}", [("sessionId", "sessionId")], ["cascade", "sharedOnly", "softDelete"], Json, Ok),
    $crate::METHOD_SESSION_SHARE => share_session($crate::SessionShareParams) -> $crate::SessionShareResponse =>
        ["Share a session with the universe", "Moves an unshared root session to universe visibility; its delegated children follow it. session/unshare moves it back. Refused on a bot's session, a delegated child, and a session already shared. Core applies it for any caller of the method; who may share is the caller's gate's decision."], access: $crate::MethodAccess::Universe($crate::UniverseAction::ShareSession),
        http: (POST, "/api/v1/universes/{universe}/sessions/{sessionId}/share", [("sessionId", "sessionId")], [], Json, Ok),
    $crate::METHOD_SESSION_UNSHARE => unshare_session($crate::SessionUnshareParams) -> $crate::SessionUnshareResponse =>
        ["Make a shared session unshared", "Moves a shared root session back to restricted visibility; its delegated children follow it. Open event streams are not cut off. Refused on a bot's session, a delegated child, and a session that is not shared. Core applies it for any caller of the method; who may unshare is the caller's gate's decision."], access: $crate::MethodAccess::Universe($crate::UniverseAction::ShareSession),
        http: (POST, "/api/v1/universes/{universe}/sessions/{sessionId}/unshare", [("sessionId", "sessionId")], [], Json, Ok),
    $crate::METHOD_SESSION_EVENTS_FOLLOW => follow_session($crate::SessionFollowParams) -> () =>
        ["Follow one session transcript", "Requires Accept: text/event-stream. Apply durable events and then draft changes before rendering. A frame that commits an item removes its draft. On disconnect, reconnect after the last applied sequence and rebuild drafts from the new stream. Streams rotate after 15 minutes."], streaming: $crate::SESSION_FOLLOW_NOTIFICATIONS, access: $crate::MethodAccess::Universe($crate::UniverseAction::Read),
        http: (GET, "/api/v1/universes/{universe}/sessions/{sessionId}/follow", [("sessionId", "sessionId")], ["after"], Sse, Ok),
    $crate::METHOD_SESSION_EVENTS_READ => read_session_events($crate::SessionEventsReadParams) -> $crate::SessionEventsReadResponse =>
        ["Read the session event stream", "Returns chronological events. Forward (default) follows after and supports long-polling. Backward reads the latest window below before (or the head); pass nextCursor as before until complete. Follow live events after the initial backward headCursor. Windows may split runs/tool batches; keep historical reconstruction separate from live controls."], access: $crate::MethodAccess::Universe($crate::UniverseAction::Read),
        http: (GET, "/api/v1/universes/{universe}/sessions/{sessionId}/events", [("sessionId", "sessionId")], ["after", "before", "direction", "limit", "waitMs"], Json, Ok),
    $crate::METHOD_SESSION_CONTEXT_APPEND => append_context($crate::ContextAppendParams) -> $crate::ContextAppendResponse =>
        ["Append keyed session context", "Admits a batch of keyed context entries with per-entry results. The same content under a key is a no-op. Different content replaces the earlier entry, which leaves active context, and goes last under a new id; a catalog supersedes instead. Invalid input can fail one entry without discarding successful entries."], access: $crate::MethodAccess::Universe($crate::UniverseAction::ControlSession),
        http: (POST, "/api/v1/universes/{universe}/sessions/{sessionId}/context/append", [("sessionId", "sessionId")], [], Json, Ok),
    $crate::METHOD_SESSION_CONTEXT_REMOVE => remove_context($crate::ContextRemoveParams) -> $crate::ContextRemoveResponse =>
        ["Remove keyed session context", "Removes active entries by stable key with per-key results. Missing keys are idempotent no-ops; runtime-reserved run keys cannot be removed."], access: $crate::MethodAccess::Universe($crate::UniverseAction::ControlSession),
        http: (POST, "/api/v1/universes/{universe}/sessions/{sessionId}/context/remove", [("sessionId", "sessionId")], [], Json, Ok),
    $crate::METHOD_SESSION_CONTEXT_REPLACE => replace_context($crate::ContextReplaceParams) -> $crate::ContextReplaceResponse =>
        ["Replace session context entries", "Replaces active tool results and user messages in place by entry id, with per-entry results, e.g. to withdraw content the provider rejects. Entries keep their ids, positions, and kinds, so a tool result takes only text and its call stays answered. Refused while a run is active; ids no longer in context report absent."], access: $crate::MethodAccess::Universe($crate::UniverseAction::ControlSession),
        http: (POST, "/api/v1/universes/{universe}/sessions/{sessionId}/context/replace", [("sessionId", "sessionId")], [], Json, Ok),
    $crate::METHOD_SESSION_CONTEXT_COMPACT => compact_context($crate::ContextCompactParams) -> $crate::ContextCompactResponse =>
        ["Compact session context", "Requests one standalone compaction in any automatic mode, including Disabled. Returns once it is accepted, running or queued until a safe turn boundary, not when it finishes. A refusal, such as one already pending, fails the call. Session events report the outcome; a failed one leaves the context unchanged. A wait that runs out fails with operationPending."], access: $crate::MethodAccess::Universe($crate::UniverseAction::ControlSession),
        http: (POST, "/api/v1/universes/{universe}/sessions/{sessionId}/context/compact", [("sessionId", "sessionId")], [], Json, Ok),
    $crate::METHOD_SESSION_RUNS_START => start_run($crate::RunStartParams) -> $crate::RunStartResponse =>
        ["Start an agent run", "Returns once the run is accepted — queued behind an active run, or running — not when it finishes. A compacting session holds the request; if the wait runs out the call fails with operationPending and the submission id, and the run still starts later. Retrying with that id cannot start a second run. Follow session events or reread the session."], access: $crate::MethodAccess::Universe($crate::UniverseAction::ControlSession),
        http: (POST, "/api/v1/universes/{universe}/sessions/{sessionId}/runs", [("sessionId", "sessionId")], [], Json, Ok),
    $crate::METHOD_SESSION_RUNS_LIST => list_runs($crate::RunListParams) -> $crate::RunListResponse =>
        ["List session runs", "Returns a newest-first keyset page of bounded run summaries, from current state for recent runs and from the session's log for older ones."], access: $crate::MethodAccess::Universe($crate::UniverseAction::Read),
        http: (GET, "/api/v1/universes/{universe}/sessions/{sessionId}/runs", [("sessionId", "sessionId")], ["cursor", "limit"], Json, Ok),
    $crate::METHOD_SESSION_RUNS_READ => read_run($crate::RunReadParams) -> $crate::RunReadResponse =>
        ["Read one session run", "Projects one run from its events. A run past the server's detail limit keeps its opening and its most recent turns and sets earlierEventsOmitted; session/events/read has the rest."], access: $crate::MethodAccess::Universe($crate::UniverseAction::Read),
        http: (GET, "/api/v1/universes/{universe}/sessions/{sessionId}/runs/{runId}", [("sessionId", "sessionId"), ("runId", "runId")], [], Json, Ok),
    $crate::METHOD_SESSION_RUNS_CANCEL => cancel_run($crate::RunCancelParams) -> $crate::RunCancelResponse =>
        ["Cancel a run", "Requests cancellation of the named queued or active run and returns its summary; observe session events for terminal completion. In-flight model and tool activity is aborted; no grace turn runs."], access: $crate::MethodAccess::Universe($crate::UniverseAction::StopSession),
        http: (POST, "/api/v1/universes/{universe}/sessions/{sessionId}/runs/{runId}/cancel", [("sessionId", "sessionId"), ("runId", "runId")], [], Json, Ok),
    $crate::METHOD_SESSION_INTERACTIONS_RESPOND => respond_interactions($crate::InteractionsRespondParams) -> $crate::InteractionsRespondResponse =>
        ["Respond to session interactions", "Accepts or declines open approvals and questions, with values for a question's fields. Responses apply independently; the first valid one settles an interaction. An accepted non-blocking answer steers the active run or starts one, named by deliveredTo. A response whose wait runs out reports pending and can still apply."], access: $crate::MethodAccess::Universe($crate::UniverseAction::ControlSession),
        http: (POST, "/api/v1/universes/{universe}/sessions/{sessionId}/interactions/respond", [("sessionId", "sessionId")], [], Json, Ok),
    $crate::METHOD_SESSION_RUNS_STEER => steer_run($crate::RunSteerParams) -> $crate::RunSteerResponse =>
        ["Steer the active run", "Steer only the named run. Native await returns early; joined calls and blocking interactions do not. For new input, retry with the same submissionId; enqueueIfFinished starts a follow-up if the target finished. Send queuedRunId instead of items to convert a queued message. External agents must acknowledge steering."], access: $crate::MethodAccess::Universe($crate::UniverseAction::ControlSession),
        http: (POST, "/api/v1/universes/{universe}/sessions/{sessionId}/runs/{runId}/steer", [("sessionId", "sessionId"), ("runId", "runId")], [], Json, Ok),
    $crate::METHOD_SESSION_SKILLS_LIST => list_skills($crate::SkillListParams) -> $crate::SkillListResponse =>
        ["List available session skills", "Returns separate VFS and environment catalogs with source, reference, availability, readable skill paths, and warnings. Refreshes only when open with no active or queued run, without waking environments. Absent catalogs are omitted."], access: $crate::MethodAccess::Universe($crate::UniverseAction::Read),
        http: (GET, "/api/v1/universes/{universe}/sessions/{sessionId}/skills", [("sessionId", "sessionId")], [], Json, Ok),
    $crate::METHOD_ENVIRONMENTS_VARIABLES_PUT => put_environment_variables($crate::EnvironmentVariablePutParams) -> $crate::EnvironmentVariablePutResponse =>
        ["Set environment variables", "Sets one or several variables that commands in the environment receive: plain values, or secrets from a retrievable credential or a bindable model API key provider in one of the universe's vaults. All or none are set; createOnly refuses names that exist. PATH, HOME and names starting with LIGHTSPEED_ are refused. Secret material is never returned."], access: $crate::MethodAccess::Universe($crate::UniverseAction::ConfigureResource),
        http: (PUT, "/api/v1/universes/{universe}/environments/{environmentId}/variables", [("environmentId", "environmentId")], [], Json, Ok),
    $crate::METHOD_ENVIRONMENTS_VARIABLES_LIST => list_environment_variables($crate::EnvironmentVariableListParams) -> $crate::EnvironmentVariableListResponse =>
        ["List environment variables", "Returns the environment's variables with their plain values or the source of their secret, and why a variable cannot be delivered at the moment. Resolved secrets are never returned."], access: $crate::MethodAccess::Universe($crate::UniverseAction::Read),
        http: (GET, "/api/v1/universes/{universe}/environments/{environmentId}/variables", [("environmentId", "environmentId")], [], Json, Ok),
    $crate::METHOD_ENVIRONMENTS_VARIABLES_DELETE => delete_environment_variable($crate::EnvironmentVariableDeleteParams) -> $crate::EnvironmentVariableDeleteResponse =>
        ["Delete an environment variable", "Removes one variable without touching the credential or provider it names. Running programs keep what they have."], access: $crate::MethodAccess::Universe($crate::UniverseAction::ConfigureResource),
        http: (DELETE, "/api/v1/universes/{universe}/environments/{environmentId}/variables/{name}", [("environmentId", "environmentId"), ("name", "name")], [], Json, Ok),
    $crate::METHOD_ENVIRONMENTS_WORKSPACES_PUT => put_environment_workspaces($crate::EnvironmentWorkspacePutParams) -> $crate::EnvironmentWorkspacePutResponse =>
        ["Connect workspaces to an environment", "Makes VFS workspaces folders on the machine that are kept the same, or changes such connections. With access edit, changes on the machine go to the workspace too. All or none are written. A new folder must be empty. The first sync wakes no sleeping machine. Switching to read saves the machine's changes first, or is refused unless force is set."], access: $crate::MethodAccess::Universe($crate::UniverseAction::ConfigureResource),
        http: (PUT, "/api/v1/universes/{universe}/environments/{environmentId}/workspaces", [("environmentId", "environmentId")], [], Json, Ok),
    $crate::METHOD_ENVIRONMENTS_WORKSPACES_LIST => list_environment_workspaces($crate::EnvironmentWorkspaceListParams) -> $crate::EnvironmentWorkspaceListResponse =>
        ["List an environment's connected workspaces", "Returns the workspaces that are folders on the machine, whether each is up to date, and what stays on the machine only."], access: $crate::MethodAccess::Universe($crate::UniverseAction::Read),
        http: (GET, "/api/v1/universes/{universe}/environments/{environmentId}/workspaces", [("environmentId", "environmentId")], [], Json, Ok),
    $crate::METHOD_ENVIRONMENTS_WORKSPACES_DELETE => delete_environment_workspace($crate::EnvironmentWorkspaceDeleteParams) -> $crate::EnvironmentWorkspaceDeleteResponse =>
        ["Disconnect a workspace from an environment", "Syncs a last time and ends the connection. The folder stays on the machine as an ordinary one, and the workspace is kept. If the last sync is not possible, for example because the machine is asleep, the call fails and the workspace stays connected; force disconnects it without that sync."], access: $crate::MethodAccess::Universe($crate::UniverseAction::ConfigureResource),
        http: (DELETE, "/api/v1/universes/{universe}/environments/{environmentId}/workspaces/{workspaceId}", [("environmentId", "environmentId"), ("workspaceId", "workspaceId")], ["force"], Json, Ok),
    $crate::METHOD_ENVIRONMENTS_NETWORK_READ => read_environment_network($crate::EnvironmentNetworkReadParams) -> $crate::EnvironmentNetworkReadResponse =>
        ["Read an environment's network", "Returns where the environment's programs may connect to, and what its provider last reported as active."], access: $crate::MethodAccess::Universe($crate::UniverseAction::Read),
        http: (GET, "/api/v1/universes/{universe}/environments/{environmentId}/network", [("environmentId", "environmentId")], [], Json, Ok),
    $crate::METHOD_ENVIRONMENTS_NETWORK_UPDATE => update_environment_network($crate::EnvironmentNetworkUpdateParams) -> $crate::EnvironmentNetworkUpdateResponse =>
        ["Change an environment's network", "Opens or restricts where programs may connect to, and sets or removes named destinations, all at once. Applied while the machine runs; Lightspeed retries until its provider has it. On a machine nothing can enforce it for, a restriction is stored and reported as not enforced. Connections that are already open may continue."], access: $crate::MethodAccess::Universe($crate::UniverseAction::ConfigureResource),
        http: (PATCH, "/api/v1/universes/{universe}/environments/{environmentId}/network", [("environmentId", "environmentId")], [], Json, Ok),
    $crate::METHOD_ENVIRONMENTS_CREATE => create_environment($crate::EnvironmentCreateParams) -> $crate::EnvironmentCreateResponse =>
        ["Create an environment", "Creates a provisioned environment, attributed to the caller, from a template of a provider enabled for the universe. Idempotent per requestId: same inputs, same environment; others conflict. Provisioning until the target's first envd handshake, then open; idle overrides the template default. Variables, network and workspaces are in place before a command."], access: $crate::MethodAccess::Universe($crate::UniverseAction::ConfigureResource),
        http: (POST, "/api/v1/universes/{universe}/environments", [], [], Json, Ok),
    $crate::METHOD_ENVIRONMENTS_READ => read_environment($crate::EnvironmentReadParams) -> $crate::EnvironmentReadResponse =>
        ["Read an environment", "Returns one environment: its source, lifecycle state, derived display status, state message, close reason, daemon build, and the latest provider observation."], access: $crate::MethodAccess::Universe($crate::UniverseAction::Read),
        http: (GET, "/api/v1/universes/{universe}/environments/{environmentId}", [("environmentId", "environmentId")], [], Json, Ok),
    $crate::METHOD_ENVIRONMENTS_AGENTS_LIST => list_environment_agents($crate::EnvironmentAgentListParams) -> $crate::EnvironmentAgentListResponse =>
        ["List environment agents", "Reads the configured agents advertised by the live environment daemon. An environment without configured agents returns an empty list. A powered-down environment can wake on this handshake."], access: $crate::MethodAccess::Universe($crate::UniverseAction::UseResource),
        http: (GET, "/api/v1/universes/{universe}/environments/{environmentId}/agents", [("environmentId", "environmentId")], [], Json, Ok),
    $crate::METHOD_ENVIRONMENTS_UPDATE => update_environment($crate::EnvironmentUpdateParams) -> $crate::EnvironmentUpdateResponse =>
        ["Update an environment", "Replaces the display name and caller metadata of an environment of any kind. Refused for a closed environment."], access: $crate::MethodAccess::Universe($crate::UniverseAction::ConfigureResource),
        http: (PATCH, "/api/v1/universes/{universe}/environments/{environmentId}", [("environmentId", "environmentId")], [], Json, Ok),
    $crate::METHOD_ENVIRONMENTS_LIST => list_environments($crate::EnvironmentListParams) -> $crate::EnvironmentListResponse =>
        ["List environments", "Lists the universe environments in id order, one page at a time, optionally filtered by provider, registration key, state, or metadata. Closed environments are omitted unless includeClosed is set or state is closed. Continue from nextAfter."], access: $crate::MethodAccess::Universe($crate::UniverseAction::Read),
        http: (GET, "/api/v1/universes/{universe}/environments", [], ["after", "includeClosed", "limit", "metadata", "providerId", "registrationKeyId", "state"], Json, Ok),
    $crate::METHOD_ENVIRONMENTS_CLOSE => close_environment($crate::EnvironmentCloseParams) -> $crate::EnvironmentCloseResponse =>
        ["Close an environment", "Closes an environment; idempotent. A provisioned environment moves to closing while Lightspeed asks its provider to remove the target, retrying until it is gone, then closed. External and registered environments close at once, and a connected registered daemon is told its environment closed."], access: $crate::MethodAccess::Universe($crate::UniverseAction::ConfigureResource),
        http: (POST, "/api/v1/universes/{universe}/environments/{environmentId}/close", [("environmentId", "environmentId")], [], Json, Ok),
    $crate::METHOD_ENVIRONMENTS_EXTERNAL_CREATE => create_external_environment($crate::EnvironmentExternalCreateParams) -> $crate::EnvironmentExternalCreateResponse =>
        ["Register an external environment", "Creates an open environment backed by a Lightspeed-reachable envd endpoint, attributed to the caller. Idempotent per requestId. Reachability is checked on use."], access: $crate::MethodAccess::Universe($crate::UniverseAction::ConfigureResource),
        http: (POST, "/api/v1/universes/{universe}/external-environments", [], [], Json, Ok),
    $crate::METHOD_ENVIRONMENTS_REGISTERED_PUT => put_registered_environment($crate::EnvironmentRegisteredPutParams) -> $crate::EnvironmentRegisteredPutResponse =>
        ["Declare a registered environment", "Declares a fixed machine as an open environment with a chosen id before its daemon registers. The first daemon its persistent key admits under the given name is bound to it; until then it is away and tools wait. Repeating it changes nothing; display name and metadata converge. The key and name are fixed. Conflict: an id or name in use."], access: $crate::MethodAccess::Universe($crate::UniverseAction::ConfigureResource),
        http: (PUT, "/api/v1/universes/{universe}/environments/{environmentId}/registration", [("environmentId", "environmentId")], [], Json, Ok),
    $crate::METHOD_ENVIRONMENTS_REGISTERED_RELEASE => release_registered_environment($crate::EnvironmentRegisteredReleaseParams) -> $crate::EnvironmentRegisteredReleaseResponse =>
        ["Release a declared environment's daemon", "Forgets the daemon bound to a declared environment and ends its connection, so another daemon identity may bind under the same key and name. The environment keeps its id, its name, its variables and every reference to it. No effect when no daemon is bound. Refused for an environment that was not declared."], access: $crate::MethodAccess::Universe($crate::UniverseAction::ConfigureResource),
        http: (POST, "/api/v1/universes/{universe}/environments/{environmentId}/release", [("environmentId", "environmentId")], [], Json, Ok),
    $crate::METHOD_ENVIRONMENTS_INGRESS_PUT => put_environment_ingress($crate::EnvironmentIngressPutParams) -> $crate::EnvironmentIngressPutResponse =>
        ["Configure environment ingress", "Enables or disables ingress for an open provisioned environment. Access defaults to universe members. Specify public to allow anyone to connect. Returns source.publicEndpoint and source.ingressAccess. Providers without ingress reject the request. Retry if the provider is unreachable or times out."], access: $crate::MethodAccess::Universe($crate::UniverseAction::ConfigureResource),
        http: (PUT, "/api/v1/universes/{universe}/environments/{environmentId}/ingress", [("environmentId", "environmentId")], [], Json, Ok),
    $crate::METHOD_ENVIRONMENTS_POWER_PUT => put_environment_power($crate::EnvironmentPowerPutParams) -> $crate::EnvironmentPowerPutResponse =>
        ["Set environment power", "Synchronously moves an open provisioned environment's target to running, paused, suspended, or stopped via its provider and records the observation; the provider may also change power on idle. Rejected without provider power control or when the template lacks the state; an internal error, safe to retry, when the provider is unreachable or times out."], access: $crate::MethodAccess::Universe($crate::UniverseAction::ConfigureResource),
        http: (PUT, "/api/v1/universes/{universe}/environments/{environmentId}/power", [("environmentId", "environmentId")], [], Json, Ok),
    $crate::METHOD_ENVIRONMENTS_COMMANDS_START => start_environment_command($crate::EnvironmentCommandStartParams) -> $crate::EnvironmentCommandStartResponse =>
        ["Start a command", "Runs one command on an environment, without a session, and waits up to waitMs for its end. A repeated start with the same commandId and command answers the command that is there. Only the machine keeps the result: fetch it within two hours. Retry environmentNotReady with backoff, and operationPending with the same commandId."], access: $crate::MethodAccess::Universe($crate::UniverseAction::UseResource),
        http: (POST, "/api/v1/universes/{universe}/environments/{environmentId}/commands", [("environmentId", "environmentId")], [], Json, Ok),
    $crate::METHOD_ENVIRONMENTS_COMMANDS_READ => read_environment_command($crate::EnvironmentCommandReadParams) -> $crate::EnvironmentCommandReadResponse =>
        ["Read a command", "Returns the state of a command that environments/commands/start began and a page of its output, from the beginning, from after, or the last tailBytes. Waits up to waitMs for its end. Once its end was read with all output, the machine keeps the result for one more minute."], access: $crate::MethodAccess::Universe($crate::UniverseAction::UseResource),
        http: (GET, "/api/v1/universes/{universe}/environments/{environmentId}/commands/{commandId}", [("environmentId", "environmentId"), ("commandId", "commandId")], ["after", "maxBytes", "tailBytes", "waitMs", "wake"], Json, Ok),
    $crate::METHOD_ENVIRONMENTS_COMMANDS_CANCEL => cancel_environment_command($crate::EnvironmentCommandCancelParams) -> $crate::EnvironmentCommandCancelResponse =>
        ["Cancel a command", "Asks a command and what it started to stop, and ends them by force after a grace period, or at once with force. Returns the state right after that; read the command to see how it ended. Wakes a sleeping machine."], access: $crate::MethodAccess::Universe($crate::UniverseAction::UseResource),
        http: (POST, "/api/v1/universes/{universe}/environments/{environmentId}/commands/{commandId}/cancel", [("environmentId", "environmentId"), ("commandId", "commandId")], [], Json, Ok),
    $crate::METHOD_ENVIRONMENTS_PROVIDERS_LIST => list_available_environment_providers($crate::AvailableEnvironmentProviderListParams) -> $crate::AvailableEnvironmentProviderListResponse =>
        ["List available environment providers", "Lists the deployment providers this universe may create environments from: those explicitly bound to this universe."], access: $crate::MethodAccess::Universe($crate::UniverseAction::Read),
        http: (GET, "/api/v1/universes/{universe}/environment-providers", [], [], Json, Ok),
    $crate::METHOD_ENVIRONMENTS_PROVIDERS_READ => read_available_environment_provider($crate::AvailableEnvironmentProviderReadParams) -> $crate::AvailableEnvironmentProviderReadResponse =>
        ["Read an available environment provider", "Returns one provider this universe may create environments from; not found when it may not. Templates and physical resource, network, and ingress policy remain provider-owned."], access: $crate::MethodAccess::Universe($crate::UniverseAction::Read),
        http: (GET, "/api/v1/universes/{universe}/environment-providers/{providerId}", [("providerId", "providerId")], [], Json, Ok),
    $crate::METHOD_ENVIRONMENTS_TEMPLATES_LIST => list_environment_templates($crate::EnvironmentTemplateListParams) -> $crate::EnvironmentTemplateListResponse =>
        ["List environment templates", "Reads templates live from the controllers of every provider available to the universe, or of one provider: compute, power states, public ingress, network rules, and default idle policy."], access: $crate::MethodAccess::Universe($crate::UniverseAction::Read),
        http: (GET, "/api/v1/universes/{universe}/environment-providers/{providerId}/templates", [("providerId", "providerId")], [], Json, Ok),
    $crate::METHOD_ENVIRONMENTS_TEMPLATES_READ => read_environment_template($crate::EnvironmentTemplateReadParams) -> $crate::EnvironmentTemplateReadResponse =>
        ["Read an environment template", "Returns one template, read live from the controller of a provider available to the universe."], access: $crate::MethodAccess::Universe($crate::UniverseAction::Read),
        http: (GET, "/api/v1/universes/{universe}/environment-providers/{providerId}/templates/{templateId}", [("providerId", "providerId"), ("templateId", "templateId")], [], Json, Ok),
    $crate::METHOD_ENVIRONMENTS_REGISTRATION_KEYS_CREATE => create_environment_registration_key($crate::EnvironmentRegistrationKeyCreateParams) -> $crate::EnvironmentRegistrationKeyCreateResponse =>
        ["Mint an environment registration key", "Creates a reusable universe-scoped key that lets outbound envd daemons register as environments. The plaintext secret is returned exactly once; only its hash is stored. Identity mode (immutable), active limit, disconnect grace, offline close-after, and expiry are the key's policy. Treat the secret like a cluster-join credential."], access: $crate::MethodAccess::Universe($crate::UniverseAction::ConfigureResource),
        http: (POST, "/api/v1/universes/{universe}/environment-registration-keys", [], [], Json, Ok),
    $crate::METHOD_ENVIRONMENTS_REGISTRATION_KEYS_PUT => put_environment_registration_key($crate::EnvironmentRegistrationKeyPutParams) -> $crate::EnvironmentRegistrationKeyPutResponse =>
        ["Declare an environment registration key", "Makes the key of this id exist with this policy and answer to exactly the supplied secret. Repeating it changes nothing. A missing key is created; a different secret retires the previous one at once, as rotation does. Conflict: a changed identity mode, a revoked key, or a secret that is or was a key's."], access: $crate::MethodAccess::Universe($crate::UniverseAction::ConfigureResource),
        http: (PUT, "/api/v1/universes/{universe}/environment-registration-keys/{registrationKeyId}", [("registrationKeyId", "registrationKeyId")], [], Json, Ok),
    $crate::METHOD_ENVIRONMENTS_REGISTRATION_KEYS_READ => read_environment_registration_key($crate::EnvironmentRegistrationKeyReadParams) -> $crate::EnvironmentRegistrationKeyReadResponse =>
        ["Read an environment registration key", "Returns the key's display prefix, policy, status, and derived environment counts; never the secret or its hash."], access: $crate::MethodAccess::Universe($crate::UniverseAction::ConfigureResource),
        http: (GET, "/api/v1/universes/{universe}/environment-registration-keys/{registrationKeyId}", [("registrationKeyId", "registrationKeyId")], [], Json, Ok),
    $crate::METHOD_ENVIRONMENTS_REGISTRATION_KEYS_LIST => list_environment_registration_keys($crate::EnvironmentRegistrationKeyListParams) -> $crate::EnvironmentRegistrationKeyListResponse =>
        ["List environment registration keys", "Lists this universe's registration keys with policy, status, and derived counts. Each key is the group of the environments it admitted."], access: $crate::MethodAccess::Universe($crate::UniverseAction::ConfigureResource),
        http: (GET, "/api/v1/universes/{universe}/environment-registration-keys", [], [], Json, Ok),
    $crate::METHOD_ENVIRONMENTS_REGISTRATION_KEYS_UPDATE => update_environment_registration_key($crate::EnvironmentRegistrationKeyUpdateParams) -> $crate::EnvironmentRegistrationKeyUpdateResponse =>
        ["Update an environment registration key", "Replaces a key's editable policy: display name, active limit, disconnect grace, offline close-after, and expiry; an omitted field is unset. The identity mode is immutable. The active limit and expiry apply to later admissions; a changed disconnect grace or offline close-after applies at the next sweep to environments whose daemon is away."], access: $crate::MethodAccess::Universe($crate::UniverseAction::ConfigureResource),
        http: (PATCH, "/api/v1/universes/{universe}/environment-registration-keys/{registrationKeyId}", [("registrationKeyId", "registrationKeyId")], [], Json, Ok),
    $crate::METHOD_ENVIRONMENTS_REGISTRATION_KEYS_ROTATE => rotate_environment_registration_key($crate::EnvironmentRegistrationKeyRotateParams) -> $crate::EnvironmentRegistrationKeyRotateResponse =>
        ["Rotate an environment registration key", "Replaces the key's secret and display prefix and retires the old secret at once. The key keeps its id, group, policy, and the environments it admitted; daemons already registered are unaffected because they never present the key again. Returns the new secret once. Refused for a revoked key."], access: $crate::MethodAccess::Universe($crate::UniverseAction::ConfigureResource),
        http: (POST, "/api/v1/universes/{universe}/environment-registration-keys/{registrationKeyId}/rotate", [("registrationKeyId", "registrationKeyId")], [], Json, Ok),
    $crate::METHOD_ENVIRONMENTS_REGISTRATION_KEYS_REVOKE => revoke_environment_registration_key($crate::EnvironmentRegistrationKeyRevokeParams) -> $crate::EnvironmentRegistrationKeyRevokeResponse =>
        ["Revoke an environment registration key", "Stops the key from admitting new daemon identities; already registered daemons keep reconnecting. With closeEnvironments, also closes every non-closed environment the key admitted. Idempotent."], access: $crate::MethodAccess::Universe($crate::UniverseAction::ConfigureResource),
        http: (POST, "/api/v1/universes/{universe}/environment-registration-keys/{registrationKeyId}/revoke", [("registrationKeyId", "registrationKeyId")], [], Json, Ok),
    $crate::METHOD_TRANSCRIPTIONS_START => start_transcription($crate::TranscriptionStartParams) -> $crate::TranscriptionResponse =>
        ["Start transcription", "Admit or rejoin a requester-scoped audio transcription. The resolved model is immutable. No session or run is created."], access: $crate::MethodAccess::Universe($crate::UniverseAction::UseResource),
        http: (POST, "/api/v1/universes/{universe}/transcriptions", [], [], Json, Ok),
    $crate::METHOD_TRANSCRIPTIONS_READ => read_transcription($crate::TranscriptionReadParams) -> $crate::TranscriptionResponse =>
        ["Read transcription", "Read status and transcript text. Caller visibility is enforced by the external gate. Unsubmitted CAS results may expire."], access: $crate::MethodAccess::Universe($crate::UniverseAction::Read),
        http: (GET, "/api/v1/universes/{universe}/transcriptions/{transcriptionId}", [("transcriptionId", "transcriptionId")], [], Json, Ok),
    $crate::METHOD_TRANSCRIPTIONS_CANCEL => cancel_transcription($crate::TranscriptionCancelParams) -> $crate::TranscriptionResponse =>
        ["Cancel transcription", "Cancel unfinished transcription. Repeated cancellation is safe; completed results remain unchanged. Caller ownership is enforced by the external gate."], access: $crate::MethodAccess::Universe($crate::UniverseAction::UseResource),
        http: (POST, "/api/v1/universes/{universe}/transcriptions/{transcriptionId}/cancel", [("transcriptionId", "transcriptionId")], [], Json, Ok),
    $crate::METHOD_MODELS_DEFAULTS_READ => read_model_defaults($crate::ModelDefaultsReadParams) -> $crate::ModelDefaultsResponse =>
        ["Read universe model defaults", "Returns the revision and the universe's agentRun and speechToText selections; an unset slot is null. Revision zero means no update has been made. Does not contact model providers."], access: $crate::MethodAccess::Universe($crate::UniverseAction::Read),
        http: (GET, "/api/v1/universes/{universe}/model-defaults", [], [], Json, Ok),
    $crate::METHOD_MODELS_DEFAULTS_PUT => put_model_defaults($crate::ModelDefaultsPutParams) -> $crate::ModelDefaultsResponse =>
        ["Set a universe model default", "Sets or explicitly clears one purpose slot; once cleared, a session naming no model is refused with modelDefaultUnset. With expectedRevision the write is refused if the defaults changed since. Existing sessions and admitted work keep their model. A model the deployment does not allow is refused with modelNotAllowed. Does not contact provider discovery."], access: $crate::MethodAccess::Universe($crate::UniverseAction::ConfigureResource),
        http: (PUT, "/api/v1/universes/{universe}/model-defaults/{slot}", [("slot", "slot")], [], Json, Ok),
    $crate::METHOD_MODELS_LIST => list_models($crate::ModelListParams) -> $crate::ModelListResponse =>
        ["Discover available models", "Queries each provider directly, with a brief process-local cache, and adds what the model catalog knows. Without an operation, it lists models that run agents or transcribe; with one, all that can be called for it. Models that may not be used are never listed. Each provider names the vault it resolved from; one that fails does not discard the others."], access: $crate::MethodAccess::Universe($crate::UniverseAction::Read),
        http: (GET, "/api/v1/universes/{universe}/models", [], ["operation", "selectableOnly"], Json, Ok),
    $crate::METHOD_MODELS_READ => read_model($crate::ModelReadParams) -> $crate::ModelReadResponse =>
        ["Read a model", "Returns one listed model, hidden or not, with the schema of the options that a direct call of it takes. A model that its provider does not list under this API kind is not found."], access: $crate::MethodAccess::Universe($crate::UniverseAction::Read),
        http: (GET, "/api/v1/universes/{universe}/models/details", [], ["apiKind", "model", "providerId"], Json, Ok),
    $crate::METHOD_MODELS_CALL => call_model($crate::ModelCallParams) -> $crate::ModelCallResponse =>
        ["Ask a model", "Runs one operation of a model without an agent or a session and answers when it has: text, JSON, decisions, images or a transcript. That takes at most five minutes. A failure that may pass is followed by up to two more attempts while there is time, so a call can cost more than once. Closing the connection cancels it. An incomplete answer is an error."], access: $crate::MethodAccess::Universe($crate::UniverseAction::UseResource),
        http: (POST, "/api/v1/universes/{universe}/models/call", [], [], Json, Ok),
    $crate::METHOD_PROFILES_CREATE => create_profile($crate::ProfileCreateParams) -> $crate::ProfileCreateResponse =>
        ["Create an agent profile", "Creates a new universe-scoped reusable profile document; use profiles/put for create-or-replace revision semantics."], access: $crate::MethodAccess::Universe($crate::UniverseAction::CreateProfile),
        http: (POST, "/api/v1/universes/{universe}/profiles", [], [], Json, Ok),
    $crate::METHOD_PROFILES_READ => read_profile($crate::ProfileReadParams) -> $crate::ProfileReadResponse =>
        ["Read an agent profile", "Returns the complete profile document, of the current revision or of an earlier one. The revisions of a deleted profile stay readable."], access: $crate::MethodAccess::Universe($crate::UniverseAction::Read),
        http: (GET, "/api/v1/universes/{universe}/profiles/{profileId}", [("profileId", "profileId")], ["revision"], Json, Ok),
    $crate::METHOD_PROFILES_LIST => list_profiles($crate::ProfileListParams) -> $crate::ProfileListResponse =>
        ["List agent profiles", "Returns lightweight summaries of universe-scoped reusable profiles."], access: $crate::MethodAccess::Universe($crate::UniverseAction::Read),
        http: (GET, "/api/v1/universes/{universe}/profiles", [], [], Json, Ok),
    $crate::METHOD_PROFILES_PUT => put_profile($crate::ProfilePutParams) -> $crate::ProfilePutResponse =>
        ["Create or replace an agent profile", "Saves the complete profile document as a new revision. If nothing changed, the current revision stays. Earlier revisions stay readable; to go back, save one of them again. Use expectedRevision from profiles/read when replacing to prevent lost updates; absence writes unconditionally."], access: $crate::MethodAccess::Universe($crate::UniverseAction::ManageProfile),
        http: (PUT, "/api/v1/universes/{universe}/profiles/{profileId}", [("profileId", "profile.profileId")], [], Json, Ok),
    $crate::METHOD_PROFILES_DELETE => delete_profile($crate::ProfileDeleteParams) -> $crate::ProfileDeleteResponse =>
        ["Delete an agent profile", "Hides the profile, so that no session can start with it. Its revisions stay, and sessions that were created or configured from it keep their configuration. Saving a profile under the same ID continues its numbering."], access: $crate::MethodAccess::Universe($crate::UniverseAction::ManageProfile),
        http: (DELETE, "/api/v1/universes/{universe}/profiles/{profileId}", [("profileId", "profileId")], [], Json, Ok),
    $crate::METHOD_PROFILES_REVISIONS_LIST => list_profile_revisions($crate::ProfileRevisionListParams) -> $crate::ProfileRevisionListResponse =>
        ["List the revisions of an agent profile", "Returns the saved states of the profile, newest first, also of one that was deleted. Read a state with profiles/read and its revision."], access: $crate::MethodAccess::Universe($crate::UniverseAction::Read),
        http: (GET, "/api/v1/universes/{universe}/profiles/{profileId}/revisions", [("profileId", "profileId")], ["before", "limit"], Json, Ok),
    $crate::METHOD_BLOBS_PUT => put_blobs($crate::BlobPutParams) -> $crate::BlobPutResponse =>
        ["Store content-addressed blobs", "Decodes and stores a batch of base64 payloads, returning immutable content references in request order. Re-uploading identical bytes is naturally deduplicated."], access: $crate::MethodAccess::Universe($crate::UniverseAction::UseResource),
        http: (POST, "/api/v1/universes/{universe}/blobs/batch", [], [], Json, Ok),
    $crate::METHOD_BLOBS_COMPOSE => compose_blob($crate::BlobComposeParams) -> $crate::BlobPutResult =>
        ["Join uploaded parts into one blob", "Streams the part blobs, in order, into blobRef and verifies its length and SHA-256 before publishing. Upload a large file as parts with blobs/upload, use blobs/has to resume, then compose. Composing existing content only renews its grace. Parts stay ordinary blobs, collected after the usual grace period."], access: $crate::MethodAccess::Universe($crate::UniverseAction::UseResource),
        http: (POST, "/api/v1/universes/{universe}/blobs/{blobRef}/compose", [("blobRef", "blobRef")], [], Json, Ok),
    $crate::METHOD_BLOBS_READ => read_blob($crate::BlobReadParams) -> Vec<u8> =>
        ["Read a content-addressed blob", "Returns the complete immutable blob of this universe as base64. Takes its hash, or the short reference that agents write in their answers. Large values count against gateway and MCP response limits."], access: $crate::MethodAccess::Universe($crate::UniverseAction::Read),
        http: (GET, "/api/v1/universes/{universe}/blobs/{blobRef}/content", [("blobRef", "blobRef")], [], BinaryDownload, Ok),
    $crate::METHOD_BLOBS_HAS => has_blobs($crate::BlobHasParams) -> $crate::BlobHasResponse =>
        ["Check blob availability", "Checks a batch of content references without returning blob bodies, preserving request order."], access: $crate::MethodAccess::Universe($crate::UniverseAction::Read),
        http: (GET, "/api/v1/universes/{universe}/blobs/presence", [], ["blobRefs"], Json, Ok),
    $crate::METHOD_VFS_SNAPSHOTS_COMMIT => commit_vfs_snapshot($crate::VfsSnapshotCommitParams) -> $crate::VfsSnapshotCommitResponse =>
        ["Commit a VFS snapshot", "Validates and stores an immutable filesystem manifest. Upload referenced file blobs first; the returned snapshot ref is content-addressed."], access: $crate::MethodAccess::Universe($crate::UniverseAction::UseResource),
        http: (POST, "/api/v1/universes/{universe}/vfs/snapshots", [], [], Json, Ok),
    $crate::METHOD_VFS_SNAPSHOTS_READ => read_vfs_snapshot($crate::VfsSnapshotReadParams) -> $crate::VfsSnapshotReadResponse =>
        ["Read a VFS snapshot", "Returns an immutable snapshot manifest and aggregate file/byte counts; file bodies remain separate blobs."], access: $crate::MethodAccess::Universe($crate::UniverseAction::Read),
        http: (GET, "/api/v1/universes/{universe}/vfs/snapshots/{snapshotRef}", [("snapshotRef", "snapshotRef")], [], Json, Ok),
    $crate::METHOD_VFS_WORKSPACES_CREATE => create_vfs_workspace($crate::VfsWorkspaceCreateParams) -> $crate::VfsWorkspaceCreateResponse =>
        ["Create a mutable VFS workspace", "Creates a universe workspace attributed to the caller at an optional seed snapshot; absence starts from a server-created empty snapshot."], access: $crate::MethodAccess::Universe($crate::UniverseAction::CreateWorkspace),
        http: (POST, "/api/v1/universes/{universe}/vfs/workspaces", [], [], Json, Ok),
    $crate::METHOD_VFS_WORKSPACES_READ => read_vfs_workspace($crate::VfsWorkspaceReadParams) -> $crate::VfsWorkspaceReadResponse =>
        ["Read a VFS workspace", "Returns workspace metadata, current head snapshot, and revision for safe updates."], access: $crate::MethodAccess::Universe($crate::UniverseAction::Read),
        http: (GET, "/api/v1/universes/{universe}/vfs/workspaces/{workspaceId}", [("workspaceId", "workspaceId")], [], Json, Ok),
    $crate::METHOD_VFS_WORKSPACES_LIST => list_vfs_workspaces($crate::VfsWorkspaceListParams) -> $crate::VfsWorkspaceListResponse =>
        ["List VFS workspaces", "Lists the mutable universe workspaces with head snapshots, sizes, and revisions."], access: $crate::MethodAccess::Universe($crate::UniverseAction::Read),
        http: (GET, "/api/v1/universes/{universe}/vfs/workspaces", [], [], Json, Ok),
    $crate::METHOD_VFS_WORKSPACES_UPDATE => update_vfs_workspace($crate::VfsWorkspaceUpdateParams) -> $crate::VfsWorkspaceUpdateResponse =>
        ["Update a VFS workspace", "Moves the workspace head to an existing snapshot, which requires use of the workspace, and updates its display name, which requires configuring it. A new name alone keeps the revision. Pass expectedRevision from a read to prevent lost updates."], access: $crate::MethodAccess::Universe($crate::UniverseAction::UseResource),
        http: (PATCH, "/api/v1/universes/{universe}/vfs/workspaces/{workspaceId}", [("workspaceId", "workspaceId")], [], Json, Ok),
    $crate::METHOD_VFS_WORKSPACES_FILES_UPDATE => update_vfs_workspace_files($crate::VfsWorkspaceFilesUpdateParams) -> $crate::VfsWorkspaceFilesUpdateResponse =>
        ["Change files of a VFS workspace", "Writes, removes and moves files without sending the others. Upload new contents first. All changes become one revision or none, and none if they change nothing. Somebody else may change other files at the same time. Say with expected what a path has to hold, and the call fails with a conflict that names every path where something else is."], access: $crate::MethodAccess::Universe($crate::UniverseAction::UseResource),
        http: (PATCH, "/api/v1/universes/{universe}/vfs/workspaces/{workspaceId}/files", [("workspaceId", "workspaceId")], [], Json, Ok),
    $crate::METHOD_VFS_WORKSPACES_DELETE => delete_vfs_workspace($crate::VfsWorkspaceDeleteParams) -> $crate::VfsWorkspaceDeleteResponse =>
        ["Delete a VFS workspace", "Deletes the mutable workspace record; immutable snapshots and blobs remain content-addressed resources."], access: $crate::MethodAccess::Universe($crate::UniverseAction::ConfigureResource),
        http: (DELETE, "/api/v1/universes/{universe}/vfs/workspaces/{workspaceId}", [("workspaceId", "workspaceId")], [], Json, Ok),
    $crate::METHOD_VFS_WORKSPACES_ENVIRONMENTS_LIST => list_vfs_workspace_environments($crate::VfsWorkspaceEnvironmentListParams) -> $crate::VfsWorkspaceEnvironmentListResponse =>
        ["List the environments a VFS workspace is connected to", "Returns the machines that have the workspace as a folder, and whether each is up to date. Connect and disconnect with environments/workspaces/put and environments/workspaces/delete."], access: $crate::MethodAccess::Universe($crate::UniverseAction::Read),
        http: (GET, "/api/v1/universes/{universe}/vfs/workspaces/{workspaceId}/environments", [("workspaceId", "workspaceId")], [], Json, Ok),
    $crate::METHOD_VFS_WORKSPACES_REVISIONS_LIST => list_vfs_workspace_revisions($crate::VfsWorkspaceRevisionListParams) -> $crate::VfsWorkspaceRevisionListResponse =>
        ["List earlier states of a VFS workspace", "Returns the states that the workspace had, newest first, with who made them and why. Read a state with vfs/snapshots/read. A state is kept for 30 days after another one has replaced it."], access: $crate::MethodAccess::Universe($crate::UniverseAction::Read),
        http: (GET, "/api/v1/universes/{universe}/vfs/workspaces/{workspaceId}/revisions", [("workspaceId", "workspaceId")], ["before", "limit"], Json, Ok),
    $crate::METHOD_VFS_WORKSPACES_REVISIONS_RESTORE => restore_vfs_workspace_revision($crate::VfsWorkspaceRevisionRestoreParams) -> $crate::VfsWorkspaceRevisionRestoreResponse =>
        ["Restore an earlier state of a VFS workspace", "Makes the state of an earlier revision the newest one, as a new revision. Nothing is lost: the state before it stays in the list. Pass expectedRevision from a read to prevent lost updates."], access: $crate::MethodAccess::Universe($crate::UniverseAction::UseResource),
        http: (POST, "/api/v1/universes/{universe}/vfs/workspaces/{workspaceId}/revisions/{revision}/restore", [("workspaceId", "workspaceId"), ("revision", "revision")], [], Json, Ok),
    $crate::METHOD_MCP_SERVERS_PUT => put_mcp_server($crate::McpServerPutParams) -> $crate::McpServerPutResponse =>
        ["Create or replace an MCP server record", "Stores the complete catalog document with its optional credential from one of the universe's vaults. A new server is attributed to the caller. Use expectedRevision when replacing; token material is never accepted or returned, but serverUrl is stored and shown as written, so keep secrets out of it."], access: $crate::MethodAccess::Universe($crate::UniverseAction::ConfigureResource),
        http: (PUT, "/api/v1/universes/{universe}/mcp/servers/{serverId}", [("serverId", "server.serverId")], [], Json, Ok),
    $crate::METHOD_MCP_SERVERS_TOOLS_DISCOVER => discover_mcp_server_tools($crate::McpServerToolsDiscoverParams) -> $crate::McpServerToolsDiscoverResponse =>
        ["Discover MCP server tools", "Connects directly to the configured MCP server with its current universe credential and returns one bounded live tools/list result. The inventory is never persisted or cached and no tool is invoked."], access: $crate::MethodAccess::Universe($crate::UniverseAction::ConfigureResource),
        http: (POST, "/api/v1/universes/{universe}/mcp/servers/{serverId}/tools/discover", [("serverId", "serverId")], [], Json, Ok),
    $crate::METHOD_MCP_SERVERS_READ => read_mcp_server($crate::McpServerReadParams) -> $crate::McpServerReadResponse =>
        ["Read an MCP server record", "Returns one catalog document with defaults, auth policy, non-secret credential binding, status, and revision; no credential value is exposed."], access: $crate::MethodAccess::Universe($crate::UniverseAction::Read),
        http: (GET, "/api/v1/universes/{universe}/mcp/servers/{serverId}", [("serverId", "serverId")], [], Json, Ok),
    $crate::METHOD_MCP_SERVERS_LIST => list_mcp_servers($crate::McpServerListParams) -> $crate::McpServerListResponse =>
        ["List MCP server records", "Lists the universe catalog entries, optionally filtered by lifecycle/configuration status."], access: $crate::MethodAccess::Universe($crate::UniverseAction::Read),
        http: (GET, "/api/v1/universes/{universe}/mcp/servers", [], ["status"], Json, Ok),
    $crate::METHOD_MCP_SERVERS_DELETE => delete_mcp_server($crate::McpServerDeleteParams) -> $crate::McpServerDeleteResponse =>
        ["Delete an MCP server record", "Deletes the catalog document. Existing session configs that reference it are not silently rewritten and may need explicit reconfiguration."], access: $crate::MethodAccess::Universe($crate::UniverseAction::ConfigureResource),
        http: (DELETE, "/api/v1/universes/{universe}/mcp/servers/{serverId}", [("serverId", "serverId")], [], Json, Ok),
    $crate::METHOD_VAULTS_LIST => list_universe_vaults($crate::UniverseVaultListParams) -> $crate::UniverseVaultListResponse =>
        ["List the universe's vaults", "Returns the vaults the universe uses in lookup order, its own first and then its shared vaults, each with the non-secret metadata of its credentials and providers. A model provider is looked up in this order and the first record with its id is used whole. Values are never returned. Each vault's contents are managed through the vault methods."], access: $crate::MethodAccess::Universe($crate::UniverseAction::Read),
        http: (GET, "/api/v1/universes/{universe}/vaults", [], [], Json, Ok),
    $crate::METHOD_CREDENTIALS_LEASE => lease_credential($crate::CredentialLeaseParams) -> $crate::CredentialLeaseResponse =>
        ["Lease a retrievable credential", "Service callers only. Resolves the current access token of a credential in the universe's own vault through the broker, records the lease, and returns it once. Cache only in memory until expiry minus margin (or at most five minutes without expiry), re-lease after target 401/403, and never persist or place the token in workflow payloads."], access: $crate::MethodAccess::Service,
        http: (POST, "/api/v1/universes/{universe}/credential-leases", [], [], Json, Ok),
    $crate::METHOD_BOTS_CREATE => create_bot($crate::BotCreateParams) -> $crate::BotCreateResponse =>
        ["Create a bot", "Creates the bot record, optionally with its triggers, and starts its controller. Fails if the bot id exists; a trigger failure rolls the bot back. Returns the created webhook triggers' ingest paths by trigger id."], access: $crate::MethodAccess::Universe($crate::UniverseAction::CreateBot),
        http: (POST, "/api/v1/universes/{universe}/bots", [], [], Json, Ok),
    $crate::METHOD_BOTS_PUT => put_bot($crate::BotPutParams) -> $crate::BotPutResponse =>
        ["Create or replace a bot document", "Replaces the mutable configuration whole and signals the controller, which applies it at its next idle boundary. Pass expectedRevision when replacing; a closed bot accepts label-only edits."], access: $crate::MethodAccess::Universe($crate::UniverseAction::ManageBot),
        http: (PUT, "/api/v1/universes/{universe}/bots/{botId}", [("botId", "bot.botId")], [], Json, Ok),
    $crate::METHOD_BOTS_READ => read_bot($crate::BotReadParams) -> $crate::BotReadResponse =>
        ["Read a bot", "Returns the bot record, its current revision, and lifecycle columns."], access: $crate::MethodAccess::Universe($crate::UniverseAction::Read),
        http: (GET, "/api/v1/universes/{universe}/bots/{botId}", [("botId", "botId")], [], Json, Ok),
    $crate::METHOD_BOTS_LIST => list_bots($crate::BotListParams) -> $crate::BotListResponse =>
        ["List bots", "Returns the roster: every bot with its trigger count, pending event count, and latest event, optionally narrowed by createdBy."], access: $crate::MethodAccess::Universe($crate::UniverseAction::Read),
        http: (GET, "/api/v1/universes/{universe}/bots", [], ["createdBy"], Json, Ok),
    $crate::METHOD_BOTS_CLOSE => close_bot($crate::BotCloseParams) -> $crate::BotCloseResponse =>
        ["Close a bot", "Terminal and idempotent: disables every trigger, drops schedules, and tells the controller to archive pending events and force-close its sessions. Returns once signalled; follow bots/state/read for closing to closed."], access: $crate::MethodAccess::Universe($crate::UniverseAction::ManageBot),
        http: (POST, "/api/v1/universes/{universe}/bots/{botId}/close", [("botId", "botId")], [], Json, Ok),
    $crate::METHOD_BOTS_DELETE => delete_bot($crate::BotDeleteParams) -> $crate::BotDeleteResponse =>
        ["Delete a bot", "Closes the bot if needed, waits for its controller to complete, retains its session history, and removes the record so the bot id is free again."], access: $crate::MethodAccess::Universe($crate::UniverseAction::ManageBot),
        http: (DELETE, "/api/v1/universes/{universe}/bots/{botId}", [("botId", "botId")], [], Json, Ok),
    $crate::METHOD_BOTS_STATE_READ => read_bot_state($crate::BotStateReadParams) -> $crate::BotStateReadResponse =>
        ["Read bot controller state", "Queries the controller workflow for its live snapshot (sessions, buffers, active and recent deliveries, budget) and lists sub-agent descendants. The controller is absent until the bot's first event."], access: $crate::MethodAccess::Universe($crate::UniverseAction::Read),
        http: (GET, "/api/v1/universes/{universe}/bots/{botId}/state", [("botId", "botId")], [], Json, Ok),
    $crate::METHOD_BOTS_SESSIONS_ROTATE => rotate_bot_session($crate::BotSessionRotateParams) -> $crate::BotSessionRotateResponse =>
        ["Rotate a bot session", "Asks the controller to close one of the bot's sessions at its next idle boundary and continue on a fresh generation; queued deliveries follow."], access: $crate::MethodAccess::Universe($crate::UniverseAction::ManageBot),
        http: (POST, "/api/v1/universes/{universe}/bots/{botId}/sessions/rotate", [("botId", "botId")], [], Json, Ok),
    $crate::METHOD_BOTS_TRIGGERS_PUT => put_bot_trigger($crate::BotTriggerPutParams) -> $crate::BotTriggerPutResponse =>
        ["Create or replace a trigger", "Validates the trigger document (CEL parses, credentials exist, one inbox per bot), reconciles its Temporal Schedule, and stores it. A poll spec edit resets the cursor; a webhook keeps its URL token. Returns a webhook's ingest path beside the view."], access: $crate::MethodAccess::Universe($crate::UniverseAction::ManageBot),
        http: (PUT, "/api/v1/universes/{universe}/bots/{botId}/triggers/{triggerId}", [("botId", "botId"), ("triggerId", "trigger.triggerId")], [], Json, Ok),
    $crate::METHOD_BOTS_TRIGGERS_READ => read_bot_trigger($crate::BotTriggerReadParams) -> $crate::BotTriggerReadResponse =>
        ["Read a trigger", "Returns one trigger with its incidents and cursor. Read a webhook's ingest path through bots/triggers/secrets/read."], access: $crate::MethodAccess::Universe($crate::UniverseAction::Read),
        http: (GET, "/api/v1/universes/{universe}/bots/{botId}/triggers/{triggerId}", [("botId", "botId"), ("triggerId", "triggerId")], [], Json, Ok),
    $crate::METHOD_BOTS_TRIGGERS_LIST => list_bot_triggers($crate::BotTriggerListParams) -> $crate::BotTriggerListResponse =>
        ["List a bot's triggers", "Returns every trigger of the bot ordered by id, without ingest paths."], access: $crate::MethodAccess::Universe($crate::UniverseAction::Read),
        http: (GET, "/api/v1/universes/{universe}/bots/{botId}/triggers", [("botId", "botId")], [], Json, Ok),
    $crate::METHOD_BOTS_TRIGGERS_SECRETS_READ => read_bot_trigger_secrets($crate::BotTriggerSecretsReadParams) -> $crate::BotTriggerSecretsReadResponse =>
        ["Read a trigger's secrets", "Returns the webhook ingest path. Its token lets the holder post events to the bot. Requires bot-management permission."], access: $crate::MethodAccess::Universe($crate::UniverseAction::ManageBot),
        http: (GET, "/api/v1/universes/{universe}/bots/{botId}/triggers/{triggerId}/secrets", [("botId", "botId"), ("triggerId", "triggerId")], [], Json, Ok),
    $crate::METHOD_BOTS_TRIGGERS_DELETE => delete_bot_trigger($crate::BotTriggerDeleteParams) -> $crate::BotTriggerDeleteResponse =>
        ["Delete a trigger", "Drops the trigger's Temporal Schedule, then the record; stored events keep their history."], access: $crate::MethodAccess::Universe($crate::UniverseAction::ManageBot),
        http: (DELETE, "/api/v1/universes/{universe}/bots/{botId}/triggers/{triggerId}", [("botId", "botId"), ("triggerId", "triggerId")], [], Json, Ok),
    $crate::METHOD_BOTS_EVENTS_ADMIT => admit_bot_event($crate::BotEventAdmitParams) -> $crate::BotEventAdmitResponse =>
        ["Admit an event manually", "Stores an operator-authored event for the bot's main session and wakes the controller. eventId is the dedupe identity; a duplicate returns the stored row."], access: $crate::MethodAccess::Universe($crate::UniverseAction::InvokeBot),
        http: (POST, "/api/v1/universes/{universe}/bots/{botId}/events", [("botId", "botId")], [], Json, Ok),
    $crate::METHOD_BOTS_EVENTS_REPLAY => replay_bot_event($crate::BotEventReplayParams) -> $crate::BotEventReplayResponse =>
        ["Replay a stored event", "Re-admits the stored envelope as a fresh event with the original routing; the replay never coalesces."], access: $crate::MethodAccess::Universe($crate::UniverseAction::ManageBot),
        http: (POST, "/api/v1/universes/{universe}/bots/{botId}/events/{seq}/replay", [("botId", "botId"), ("seq", "seq")], [], Json, Ok),
    $crate::METHOD_BOTS_EVENTS_LIST => list_bot_events($crate::BotEventListParams) -> $crate::BotEventListResponse =>
        ["List a bot's events", "Cursor-paginated event log, newest first, with outcomes; payload documents stay in the CAS."], access: $crate::MethodAccess::Universe($crate::UniverseAction::Read),
        http: (GET, "/api/v1/universes/{universe}/bots/{botId}/events", [("botId", "botId")], ["cursor", "limit"], Json, Ok),
    $crate::METHOD_BOTS_EVENTS_READ => read_bot_event($crate::BotEventReadParams) -> $crate::BotEventReadResponse =>
        ["Read an event by number", "Returns the event row and its full stored envelope document."], access: $crate::MethodAccess::Universe($crate::UniverseAction::Read),
        http: (GET, "/api/v1/universes/{universe}/bots/{botId}/events/{seq}", [("botId", "botId"), ("seq", "seq")], [], Json, Ok),
    $crate::METHOD_BOTS_FILTERS_TEST => test_bot_filter($crate::BotFilterTestParams) -> $crate::BotFilterTestResponse =>
        ["Test a CEL filter", "Evaluates a filter against one payload or a sample of recent stored events, reporting matches and evaluation errors without changing anything."], access: $crate::MethodAccess::Universe($crate::UniverseAction::ManageBot),
        http: (POST, "/api/v1/universes/{universe}/bots/{botId}/filters/test", [("botId", "botId")], [], Json, Ok),
        }
    };
}

for_each_universe_operation!(api_methods);
