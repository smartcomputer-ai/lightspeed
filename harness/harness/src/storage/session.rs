//! Session event-log storage contract.

use crate::{
    BlobRef, CoreAgentCodec, CoreAgentEvent, RunId, SubagentLimits, WorkflowToolConfigEvent,
    event_kind,
    session::{EventSeq, SessionId, SessionPosition, StoredSessionEntry, UncommittedStoredEvent},
};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};
use thiserror::Error;

/// The immutable event domain of a session.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionEngine {
    #[default]
    Core,
    External,
}

impl SessionEngine {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Core => "core",
            Self::External => "external",
        }
    }

    pub fn validate_event(self, entry: &UncommittedStoredEvent) -> Result<(), SessionStoreError> {
        let is_external = entry.event.kind.starts_with(crate::external::kind::PREFIX);
        if is_external != (self == Self::External) {
            return Err(SessionStoreError::DataRejected {
                message: format!(
                    "session engine {} cannot accept {}",
                    self.as_str(),
                    entry.event.kind
                ),
            });
        }
        if is_external {
            let event = crate::external::ExternalCodec
                .decode_event(&entry.event)
                .map_err(|error| SessionStoreError::DataRejected {
                    message: error.to_string(),
                })?;
            if event.run_id().map(|run| run.to_string()).as_ref() != entry.joins.get("run_id") {
                return Err(SessionStoreError::DataRejected {
                    message: "external event and run join disagree".into(),
                });
            }
        }
        Ok(())
    }
}

/// Mirrors the native receipt index, including older steering entries
/// written before their submission ID was included in joins.
pub fn native_submission_key(event: &UncommittedStoredEvent) -> Option<&str> {
    let path = match event.event.kind.as_str() {
        event_kind::RUN_ACCEPTED => "/run/accepted/submission_id",
        event_kind::RUN_STEERING_ACCEPTED => "/run/steering_accepted/submission_id",
        _ => return None,
    };
    event
        .joins
        .get("submission_id")
        .map(String::as_str)
        .or_else(|| event.event.payload.pointer(path)?.as_str())
}

/// What a stored event means for work that one session gave to another.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AssignmentEvent {
    /// The target took the work. Stores refuse this without a claimed assignment.
    Accepted {
        run_id: u64,
        submission_id: crate::SubmissionId,
    },
    /// A run ended. If it belongs to an assignment, that one is released.
    Ended { run_id: u64 },
}

/// Both engines publish the accepted submission before they start its work.
pub fn assignment_event(
    event: &crate::StoredEvent,
) -> Result<Option<AssignmentEvent>, SessionStoreError> {
    let invalid = |message: String| SessionStoreError::DataRejected { message };
    let accepted = |run_id: u64, submission_id: Option<crate::SubmissionId>| {
        submission_id
            .filter(|id| id.as_str().starts_with(crate::SUBAGENT_SUBMISSION_PREFIX))
            .map(|submission_id| AssignmentEvent::Accepted {
                run_id,
                submission_id,
            })
    };
    let kind = event.kind.as_str();
    if kind == event_kind::RUN_ACCEPTED || is_terminal_run_kind(kind) {
        if kind.starts_with(crate::external::kind::PREFIX) {
            let event = crate::external::ExternalCodec
                .decode_event(event)
                .map_err(|error| invalid(error.to_string()))?;
            return Ok(event
                .run_id()
                .map(|run_id| AssignmentEvent::Ended { run_id }));
        }
        let event = CoreAgentCodec
            .decode_event(event)
            .map_err(|error| invalid(error.to_string()))?;
        return Ok(match event {
            CoreAgentEvent::Run(crate::RunEvent::Accepted(run)) => {
                accepted(run.run_id.as_u64(), run.submission_id)
            }
            CoreAgentEvent::Run(
                crate::RunEvent::Completed { run_id, .. }
                | crate::RunEvent::Failed { run_id, .. }
                | crate::RunEvent::Cancelled { run_id, .. }
                | crate::RunEvent::ForceCancelled { run_id, .. }
                | crate::RunEvent::QueuedCancelled { run_id, .. },
            ) => Some(AssignmentEvent::Ended {
                run_id: run_id.as_u64(),
            }),
            _ => return Err(invalid(format!("invalid run event {kind}"))),
        });
    }
    if kind == crate::external::kind::RUN_ACCEPTED {
        let crate::external::ExternalEvent::RunAccepted {
            run_id,
            submission_id,
            ..
        } = crate::external::ExternalCodec
            .decode_event(event)
            .map_err(|error| invalid(error.to_string()))?
        else {
            return Err(invalid("invalid accepted external run".into()));
        };
        return Ok(accepted(run_id, submission_id));
    }
    Ok(None)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DisplayNameSource {
    User,
    Agent,
    System,
}

impl DisplayNameSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Agent => "agent",
            Self::System => "system",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionRecord {
    #[serde(default)]
    pub engine: SessionEngine,
    #[serde(default)]
    pub revision: u64,
    #[serde(default)]
    pub summary: super::summary::SessionSummary,
    pub session_id: SessionId,
    /// Human-readable name. Store metadata only — never part of the event
    /// log or deterministic replay.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name_source: Option<DisplayNameSource>,
    /// Descriptive key/value metadata (bounded at the API boundary). Store
    /// metadata only — never part of the event log or deterministic replay.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub metadata: BTreeMap<String, String>,
    /// Cheap, durable projection of the CoreAgent lifecycle. The event log
    /// remains authoritative; stores update this alongside event appends.
    #[serde(default)]
    pub lifecycle_status: SessionLifecycleStatus,
    /// Sequence of the terminal lifecycle event. Besides auditing closure,
    /// this lets forks derive lifecycle state at their branch point without
    /// replaying inherited history.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closed_at_seq: Option<EventSeq>,
    /// Observation time of the terminal lifecycle event.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closed_at_ms: Option<u64>,
    /// What the session is doing now, projected from run events for lists.
    /// Stores keep it with the display summary, apart from the catalog row;
    /// the event log remains authoritative.
    #[serde(default)]
    pub activity: SessionActivity,
    /// Immutable owner of this session's retention tree. Fresh sessions and
    /// config-only clones own themselves; forks and delegated children inherit
    /// their source/parent root.
    pub retention_root_session_id: SessionId,
    /// Root-only automatic-deletion policy. Descendants always store `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delete_after_close_ms: Option<u64>,
    /// Materialized root-only deadline derived from close time and policy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delete_at_ms: Option<u64>,
    /// Cheap catalog/list projection of immutable lifecycle ownership. True only
    /// when the session's declaration names a lifecycle controller; a declaration
    /// holding only workflow tools leaves it false.
    #[serde(default)]
    pub lifecycle_controlled: bool,
    pub head: Option<SessionPosition>,
    pub source_session_id: Option<SessionId>,
    pub source_seq: Option<EventSeq>,
    /// Typed provenance of a delegated (sub-agent) session. Set at creation
    /// and never changed; provenance, not ownership. `source_session_id`
    /// is clone/fork content ancestry and stays empty for profile spawns.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<SessionOrigin>,
    #[serde(default)]
    pub created_at_ms: u64,
    #[serde(default)]
    pub updated_at_ms: u64,
}

impl SessionRecord {
    fn rename(&mut self, name: Option<String>, source: Option<DisplayNameSource>) {
        let source = name.as_ref().and(source);
        if self.display_name != name || self.display_name_source != source {
            self.display_name = name;
            self.display_name_source = source;
            self.revision += 1;
        }
    }

    /// The immutable lineage and engine must match on follow-up and replay.
    pub fn accepts_subagent_assignment(
        &self,
        origin: &SessionOrigin,
        engine: SessionEngine,
    ) -> bool {
        self.engine == engine
            && self.lifecycle_status != SessionLifecycleStatus::Closed
            && self.origin.as_ref().is_some_and(|owner| {
                owner.parent_session_id == origin.parent_session_id
                    && owner.root_session_id == origin.root_session_id
                    && owner.agent == origin.agent
            })
    }

    pub fn ensure_core_fork_history(&self) -> Result<(), SessionStoreError> {
        if self.engine == SessionEngine::External {
            return Err(SessionStoreError::ExternalSessionCannotBranch {
                session_id: self.session_id.clone(),
            });
        }
        Ok(())
    }

    pub fn ensure_branchable(&self) -> Result<(), SessionStoreError> {
        self.ensure_core_fork_history()?;
        if self.lifecycle_controlled {
            return Err(SessionStoreError::LifecycleControlledSessionCannotBranch {
                session_id: self.session_id.clone(),
            });
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionOrigin {
    pub kind: SessionOriginKind,
    pub parent_session_id: SessionId,
    pub parent_run_id: u64,
    /// The tree root: the nearest ancestor without an origin. Root-scoped
    /// limits count every session whose origin names this root.
    pub root_session_id: SessionId,
    /// Absolute depth from the root (a root's direct child is depth 1).
    pub depth: u32,
    pub invocation_id: String,
    #[serde(flatten)]
    pub agent: SubagentOriginAgent,
    /// Effective limits pinned at spawn: the parent's grant attenuated by
    /// the parent's own origin limits.
    pub limits: SubagentLimits,
}

/// Native children retain the serialized profile pin used by existing rows.
/// External delegates pin the environment and its advertised agent ID.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SubagentOriginAgent {
    Profile {
        profile_id: String,
        profile_revision: u64,
    },
    External {
        external: crate::SubagentExternalConfig,
    },
    /// Its parent wrote the configuration. The revision is the one that it started with.
    Config { config_revision: u64 },
}

impl SubagentOriginAgent {
    pub fn name(&self) -> &str {
        match self {
            Self::Profile { profile_id, .. } => profile_id,
            Self::External { external } => &external.agent_id,
            Self::Config { .. } => "own configuration",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionOriginKind {
    Subagent,
}

/// Which root-scoped limit a session creation exceeded.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionOriginLimit {
    MaxDepth,
    MaxConcurrent,
}

impl std::fmt::Display for SessionOriginLimit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::MaxDepth => "maxDepth",
            Self::MaxConcurrent => "maxConcurrent",
        })
    }
}

/// Check lineage depth for all children. When reserving an assignment, also
/// check the number of outstanding assignments under the same root lock.
pub fn check_origin_limits(
    origin: &SessionOrigin,
    active_assignments: Option<u64>,
) -> Result<(), SessionStoreError> {
    let exceeded = |limit, max: u64, actual: u64| SessionStoreError::OriginLimitExceeded {
        root_session_id: origin.root_session_id.clone(),
        limit,
        max,
        actual,
    };
    if u64::from(origin.depth) > u64::from(origin.limits.max_depth) {
        return Err(exceeded(
            SessionOriginLimit::MaxDepth,
            u64::from(origin.limits.max_depth),
            u64::from(origin.depth),
        ));
    }
    if let Some(active_assignments) = active_assignments
        && active_assignments >= u64::from(origin.limits.max_concurrent)
    {
        return Err(exceeded(
            SessionOriginLimit::MaxConcurrent,
            u64::from(origin.limits.max_concurrent),
            active_assignments,
        ));
    }
    Ok(())
}

/// What a session is doing now, as lists show it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionActivity {
    #[default]
    Idle,
    /// A run has started and not yet ended.
    Working,
    /// The active run is parked on approvals: it needs a person.
    Waiting,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionLifecycleStatus {
    #[default]
    New,
    Open,
    Closed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateSession {
    pub session_id: SessionId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name_source: Option<DisplayNameSource>,
    /// Descriptive metadata stamped at creation; validated by the caller.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub metadata: BTreeMap<String, String>,
    /// Delegation provenance. Stores treat the creation as the root-scoped
    /// reservation: the parent and root must exist and the origin's limits
    /// must hold, atomically with the insert.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<SessionOrigin>,
    /// Root-only automatic deletion after close. Delegated children must omit
    /// this because they inherit their parent's retention root.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delete_after_close_ms: Option<u64>,
    pub created_at_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateClonedSession {
    pub source_session_id: SessionId,
    pub session_id: SessionId,
    pub created_at_ms: u64,
    #[serde(default)]
    pub opening_events: Vec<UncommittedStoredEvent>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateForkedSession {
    pub source_session_id: SessionId,
    pub session_id: SessionId,
    /// Branch point in the source session's effective log. `0` means an empty
    /// inherited prefix; the child then appends from seq 1.
    pub source_seq: EventSeq,
    pub created_at_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeleteClosedSessions {
    pub session_id: SessionId,
    pub cascade: bool,
    /// Present only for retention-reaper deletion. The root must still have a
    /// materialized deadline at or before this observation time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub due_at_or_before_ms: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeleteClosedSessionsResult {
    pub target: SessionRecord,
    pub deleted_session_ids: Vec<SessionId>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppendSessionEvents {
    pub session_id: SessionId,
    pub expected_head: Option<SessionPosition>,
    pub events: Vec<UncommittedStoredEvent>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppendSessionEventsResult {
    pub entries: Vec<StoredSessionEntry>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadSessionEvents {
    pub session_id: SessionId,
    pub after: Option<EventSeq>,
    pub limit: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionPage {
    pub entries: Vec<StoredSessionEntry>,
    pub next_after: Option<EventSeq>,
    pub complete: bool,
}

/// Disposable pointer to a CAS-backed reducer checkpoint. The event log is
/// authoritative; stores may return no checkpoint support at all.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionCheckpoint {
    pub session_id: SessionId,
    pub through_seq: EventSeq,
    pub format_version: u32,
    pub state_ref: BlobRef,
    pub lineage_source_session_id: Option<SessionId>,
    pub lineage_source_seq: Option<EventSeq>,
    pub byte_len: u64,
    pub created_at_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdvanceSessionCheckpoint {
    pub checkpoint: SessionCheckpoint,
}

/// Inclusive upper fence plus exclusive lower cursor for bounded event reads.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadSessionEventRange {
    pub session_id: SessionId,
    pub after: EventSeq,
    pub through: EventSeq,
    pub limit: usize,
}

/// Which pruned runs to read back: the `limit` highest run ids below `before`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadRunRecordEntries {
    pub session_id: SessionId,
    pub before: RunId,
    pub limit: usize,
}

impl ReadRunRecordEntries {
    /// The run ids asked for, as a half-open range. A session numbers its runs from
    /// one with no gaps, so a page of runs is a page of ids.
    pub fn run_ids(&self) -> std::ops::Range<u64> {
        let before = self.before.as_u64();
        let limit = u64::try_from(self.limit).unwrap_or(u64::MAX);
        before.saturating_sub(limit).max(1)..before.max(1)
    }
}

/// Keyset cursor for [`SessionStore::list_sessions`]: the sort key of the
/// last row of the previous page (most-recently-updated-first ordering).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionListCursor {
    pub updated_at_ms: u64,
    pub session_id: SessionId,
}

/// Keyset cursor for [`SessionStore::list_retention_roots_due_for_deletion`]:
/// the sort key of the last root of the previous page. A root that cannot be
/// deleted keeps its deadline, so only a position gets a walk past it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RetentionRootCursor {
    pub delete_at_ms: u64,
    pub session_id: SessionId,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListSessions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<SessionListCursor>,
    pub limit: usize,
    /// Only closed sessions (`true`), or only new and open ones (`false`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closed: Option<bool>,
    /// Only sessions whose root a lifecycle controller owns (`true`) or none
    /// owns (`false`); sub-agents follow their root.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lifecycle_controlled: Option<bool>,
    /// Only sessions with an origin (`true`), or only roots (`false`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent: Option<bool>,
    /// Only sessions whose origin names this parent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<SessionId>,
    /// Only these root sessions and their sub-agents. Empty means no filter.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub trees: Vec<SessionId>,
    /// Only sessions matching every entry. Empty values mean key presence;
    /// non-empty values mean exact key/value containment. An empty map means
    /// no metadata filter.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub metadata: BTreeMap<String, String>,
}

/// Exact metadata containment match. An empty filter matches everything.
pub fn metadata_matches(
    record: &BTreeMap<String, String>,
    filter: &BTreeMap<String, String>,
) -> bool {
    filter
        .iter()
        .all(|(key, value)| record.get(key) == Some(value))
}

/// Session metadata filters additionally use an empty value as the
/// unambiguous sentinel for key presence because stored metadata values may
/// not be empty.
pub fn session_metadata_matches(
    record: &BTreeMap<String, String>,
    filter: &BTreeMap<String, String>,
) -> bool {
    filter.iter().all(|(key, value)| {
        if value.is_empty() {
            record.contains_key(key)
        } else {
            record.get(key) == Some(value)
        }
    })
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionListPage {
    pub sessions: Vec<SessionRecord>,
    /// Present when more rows exist past this page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<SessionListCursor>,
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum SessionStoreError {
    #[error("session already exists: {session_id}")]
    SessionAlreadyExists { session_id: SessionId },

    #[error("session not found: {session_id}")]
    SessionNotFound { session_id: SessionId },

    #[error("expected head mismatch for {session_id}: expected {expected:?}, actual {actual:?}")]
    ExpectedHeadMismatch {
        session_id: SessionId,
        expected: Option<SessionPosition>,
        actual: Option<SessionPosition>,
    },

    #[error("invalid page limit: {limit}")]
    InvalidLimit { limit: usize },

    #[error("invalid session retention: {message}")]
    InvalidRetention { message: String },

    #[error("invalid fork point for {session_id} at seq {source_seq}: {message}")]
    InvalidForkPoint {
        session_id: SessionId,
        source_seq: EventSeq,
        message: String,
    },

    #[error("session origin limit {limit} exceeded for root {root_session_id}: {actual} of {max}")]
    OriginLimitExceeded {
        root_session_id: SessionId,
        limit: SessionOriginLimit,
        max: u64,
        actual: u64,
    },

    #[error("session is not closed: {session_id} ({lifecycle_status:?})")]
    SessionNotClosed {
        session_id: SessionId,
        lifecycle_status: SessionLifecycleStatus,
    },

    #[error("session has retention children; retry with cascade: {session_id}")]
    SessionHasChildren { session_id: SessionId },

    #[error("session retention is owned by {retention_root_session_id}, not {session_id}")]
    SessionRetentionOwnedBy {
        session_id: SessionId,
        retention_root_session_id: SessionId,
    },

    #[error("session retention deadline is no longer due: {session_id}")]
    SessionRetentionNotDue { session_id: SessionId },

    #[error("session tree contains an open session: {session_id} ({lifecycle_status:?})")]
    SessionTreeNotClosed {
        session_id: SessionId,
        lifecycle_status: SessionLifecycleStatus,
    },

    #[error("subagent assignment is no longer available for session {session_id}")]
    SubagentAssignmentConflict { session_id: SessionId },

    #[error("external session cannot be cloned or forked: {session_id}")]
    ExternalSessionCannotBranch { session_id: SessionId },

    #[error("lifecycle-controlled session cannot be cloned or forked: {session_id}")]
    LifecycleControlledSessionCannotBranch { session_id: SessionId },

    /// An appended entry references blobs the store does not hold. The
    /// store derives collection roots from every typed ref in an entry, so a
    /// dangling ref fails the append instead of failing a later read.
    #[error("session {session_id} event references missing blobs: {}", blob_refs.iter().map(|blob_ref| blob_ref.as_str()).collect::<Vec<_>>().join(", "))]
    MissingBlobs {
        session_id: SessionId,
        blob_refs: Vec<BlobRef>,
    },

    /// The store cannot hold a value it was given: Postgres answered with a data
    /// exception (SQLSTATE class 22), such as a NUL in a text or jsonb column, or an
    /// appended event does not decode, so it could never be read back. Nothing was
    /// written, and the same value is refused on every attempt.
    #[error("session store rejected the data: {message}")]
    DataRejected { message: String },

    #[error("session store failure: {message}")]
    Store { message: String },
}

impl SessionStoreError {
    /// The data itself is what the store refused. Nothing was written, and no
    /// retry of the same data can succeed.
    pub fn is_data_rejection(&self) -> bool {
        matches!(
            self,
            Self::MissingBlobs { .. }
                | Self::DataRejected { .. }
                | Self::SubagentAssignmentConflict { .. }
        )
    }
}

#[async_trait]
pub trait SessionStore: Send + Sync {
    async fn create_session(
        &self,
        request: CreateSession,
    ) -> Result<SessionRecord, SessionStoreError> {
        self.create_session_with_engine(request, SessionEngine::Core)
            .await
    }
    async fn create_session_with_engine(
        &self,
        request: CreateSession,
        engine: SessionEngine,
    ) -> Result<SessionRecord, SessionStoreError>;

    /// Reserve an assignment under the tree's concurrency limit, atomically with
    /// creating its child when `existing` is false. Replay keeps the same slot.
    async fn reserve_subagent_assignment(
        &self,
        execution_id: &str,
        submission_id: &crate::SubmissionId,
        child: CreateSession,
        engine: SessionEngine,
        existing: bool,
    ) -> Result<SessionRecord, SessionStoreError>;

    /// The target of an assignment, also after its work ended. `None` once it was given
    /// up before the target accepted the work, which then never starts.
    async fn subagent_assignment_child(
        &self,
        execution_id: &str,
    ) -> Result<Option<SessionId>, SessionStoreError>;

    /// Whether any assignment on this child still holds its slot.
    async fn child_has_active_assignment(
        &self,
        child_session_id: &SessionId,
    ) -> Result<bool, SessionStoreError>;

    /// Give an assignment up. Work that its target has not accepted never starts, even if
    /// the reservation reaches storage later. The end of the run and the closing of either
    /// session release it too, so a lost execution holds no slot. Returns the original
    /// target on retries, so that cleanup can resume after a crash.
    async fn release_subagent_assignment(
        &self,
        execution_id: &str,
        parent_session_id: &SessionId,
    ) -> Result<Option<SessionId>, SessionStoreError>;

    async fn load_session(
        &self,
        session_id: &SessionId,
    ) -> Result<Option<SessionRecord>, SessionStoreError>;

    /// Stable ordering for traversing an ownership tree while its sessions
    /// are being closed. Updating a child cannot move it across the cursor.
    async fn list_direct_child_ids(
        &self,
        parent: &SessionId,
        after: Option<&SessionId>,
        limit: usize,
    ) -> Result<Vec<SessionId>, SessionStoreError>;

    /// Open, owned children in session ID order. Activity changes never move a directory cursor.
    async fn list_open_children(
        &self,
        parent: &SessionId,
        after: Option<&SessionId>,
        limit: usize,
    ) -> Result<Vec<SessionRecord>, SessionStoreError>;

    /// Page session records for this store's scope, most recently updated
    /// first with session id as the tie-break, both descending.
    async fn list_sessions(
        &self,
        request: ListSessions,
    ) -> Result<SessionListPage, SessionStoreError>;

    /// Replace the session's display name (`None` clears it). Metadata only:
    /// does not touch the event log or `updated_at_ms`.
    async fn set_session_display_name(
        &self,
        session_id: &SessionId,
        display_name: Option<String>,
        display_name_source: Option<DisplayNameSource>,
    ) -> Result<SessionRecord, SessionStoreError>;

    /// Replace the session's metadata map. Metadata only: does not touch
    /// the event log or `updated_at_ms`.
    async fn set_session_metadata(
        &self,
        session_id: &SessionId,
        metadata: BTreeMap<String, String>,
    ) -> Result<SessionRecord, SessionStoreError>;

    /// Replace the root-owned automatic-deletion duration. Descendant targets
    /// are rejected rather than mutating their root implicitly.
    async fn set_session_retention(
        &self,
        session_id: &SessionId,
        delete_after_close_ms: Option<u64>,
    ) -> Result<SessionRecord, SessionStoreError>;

    /// List due retention roots in deadline order, starting after `after`.
    async fn list_retention_roots_due_for_deletion(
        &self,
        now_ms: u64,
        after: Option<&RetentionRootCursor>,
        limit: usize,
    ) -> Result<Vec<SessionRecord>, SessionStoreError>;

    /// Remove a session that never opened: a row with no events, lifecycle
    /// `new`. Such a row holds a delegation slot and blocks its tree's deletion,
    /// and it cannot be closed because it has no log. Answers whether a row went.
    /// Opened or missing sessions and rows with dependent children are left
    /// alone, so this cannot lose an opening or orphan a child that lands first.
    async fn discard_unopened_session(
        &self,
        session_id: &SessionId,
    ) -> Result<bool, SessionStoreError>;

    /// Delete a logically closed session. Implementations must perform the
    /// lifecycle check and delete atomically and reject sessions whose event
    /// history is still inherited by a fork child.
    async fn delete_closed_sessions(
        &self,
        request: DeleteClosedSessions,
    ) -> Result<DeleteClosedSessionsResult, SessionStoreError>;

    async fn delete_closed_session(
        &self,
        session_id: &SessionId,
    ) -> Result<SessionRecord, SessionStoreError> {
        self.delete_closed_sessions(DeleteClosedSessions {
            session_id: session_id.clone(),
            cascade: false,
            due_at_or_before_ms: None,
        })
        .await
        .map(|result| result.target)
    }

    async fn create_cloned_session(
        &self,
        request: CreateClonedSession,
    ) -> Result<SessionRecord, SessionStoreError>;

    async fn create_forked_session(
        &self,
        request: CreateForkedSession,
    ) -> Result<SessionRecord, SessionStoreError>;

    async fn safe_fork_seq(&self, session_id: &SessionId) -> Result<EventSeq, SessionStoreError>;

    /// Store metadata observed outside the log. An observation is accepted only
    /// while its catalog revision is current. A recovery write is a barrier
    /// against older in-flight probes, including when no failure was recorded.
    async fn record_execution_failure(
        &self,
        session_id: &SessionId,
        expected_revision: Option<u64>,
        failure: Option<super::summary::ExecutionFailure>,
        at_ms: u64,
    ) -> Result<bool, SessionStoreError> {
        let _ = (session_id, expected_revision, failure, at_ms);
        Err(SessionStoreError::Store {
            message: "execution observations unsupported by this store".into(),
        })
    }

    async fn append(
        &self,
        request: AppendSessionEvents,
    ) -> Result<AppendSessionEventsResult, SessionStoreError>;

    async fn read_after(
        &self,
        request: ReadSessionEvents,
    ) -> Result<SessionPage, SessionStoreError>;

    async fn read_range(
        &self,
        request: ReadSessionEventRange,
    ) -> Result<SessionPage, SessionStoreError> {
        if request.limit == 0 {
            return Err(SessionStoreError::InvalidLimit { limit: 0 });
        }
        let mut page = self
            .read_after(ReadSessionEvents {
                session_id: request.session_id,
                after: Some(request.after),
                limit: request.limit,
            })
            .await?;
        page.entries
            .retain(|entry| entry.position.seq <= request.through);
        page.next_after = page.entries.last().map(|entry| entry.position.seq);
        page.complete = page.complete
            || page
                .entries
                .last()
                .is_none_or(|entry| entry.position.seq >= request.through);
        Ok(page)
    }

    /// The entries a pruned run's record is rebuilt from, in log order: the
    /// [`event_kind::RUN_RECORD_KINDS`] events of the runs asked for. Reduced state
    /// keeps a recent window of run records and this serves the rest. It scans the
    /// session's log, with no index or table of its own, which suits paging back
    /// through old runs and nothing on a hot path.
    async fn read_run_record_entries(
        &self,
        request: ReadRunRecordEntries,
    ) -> Result<Vec<StoredSessionEntry>, SessionStoreError>;

    /// Pending external notes in log order up to the prompt dispatch fence.
    async fn read_external_agent_messages(
        &self,
        mut request: ReadSessionEventRange,
    ) -> Result<Vec<StoredSessionEntry>, SessionStoreError> {
        if request.limit == 0 {
            return Err(SessionStoreError::InvalidLimit { limit: 0 });
        }
        let limit = request.limit;
        let mut notes = Vec::new();
        while notes.len() < limit {
            let page = self.read_range(request.clone()).await?;
            notes.extend(
                page.entries
                    .into_iter()
                    .filter(|entry| {
                        entry.event.kind == crate::external::kind::AGENT_MESSAGE_ACCEPTED
                    })
                    .take(limit - notes.len()),
            );
            if page.complete {
                break;
            }
            let Some(next) = page.next_after else { break };
            request.after = next;
        }
        Ok(notes)
    }

    /// Native run starts and steering share a single submission namespace.
    /// Search the effective log, including a fork's inherited prefix.
    async fn native_submission_event(
        &self,
        session_id: &SessionId,
        submission_id: &crate::SubmissionId,
    ) -> Result<Option<crate::CoreAgentEntry>, SessionStoreError>;

    /// Look up the original external run admission for a caller's submission.
    async fn external_run_submission(
        &self,
        session_id: &SessionId,
        submission_id: &crate::SubmissionId,
    ) -> Result<Option<StoredSessionEntry>, SessionStoreError> {
        Ok(self
            .external_submission_event(session_id, submission_id)
            .await?
            .filter(|entry| entry.event.kind == crate::external::kind::RUN_ACCEPTED))
    }

    /// Latest admission or steering dispatch. An acknowledgement supersedes its dispatch.
    async fn external_submission_event(
        &self,
        session_id: &SessionId,
        submission_id: &crate::SubmissionId,
    ) -> Result<Option<StoredSessionEntry>, SessionStoreError>;

    async fn load_checkpoint(
        &self,
        session_id: &SessionId,
    ) -> Result<Option<SessionCheckpoint>, SessionStoreError>;

    /// Advance the checkpoint pointer. Returns false when a newer pointer
    /// already exists.
    async fn advance_checkpoint(
        &self,
        request: AdvanceSessionCheckpoint,
    ) -> Result<bool, SessionStoreError>;

    async fn head(
        &self,
        session_id: &SessionId,
    ) -> Result<Option<SessionPosition>, SessionStoreError>;
}

#[derive(Clone, Default)]
pub struct InMemorySessionStore {
    blobs: Option<super::InMemoryBlobStore>,
    inner: Arc<RwLock<InMemorySessionStoreInner>>,
}

#[derive(Default)]
struct InMemorySessionStoreInner {
    assignments: BTreeMap<String, AssignmentReservation>,
    records: BTreeMap<SessionId, SessionRecord>,
    entries: BTreeMap<SessionId, Vec<StoredSessionEntry>>,
    // Local vector offsets only. A fork shares its source's immutable prefix.
    submissions: BTreeMap<SessionId, BTreeMap<String, usize>>,
    checkpoints: BTreeMap<SessionId, SessionCheckpoint>,
}

struct AssignmentReservation {
    submission_id: Option<crate::SubmissionId>,
    parent: SessionId,
    parent_root: SessionId,
    child: Option<SessionId>,
    run_id: Option<u64>,
    released: bool,
}

impl InMemorySessionStore {
    pub fn with_blobs(mut self, blobs: super::InMemoryBlobStore) -> Self {
        self.blobs = Some(blobs);
        self
    }

    pub fn new() -> Self {
        Self::default()
    }
}

impl InMemorySessionStoreInner {
    fn native_submission(&self, session_id: &SessionId, id: &str) -> Option<&StoredSessionEntry> {
        let mut current = session_id;
        let mut through = u64::MAX;
        loop {
            if let Some(offset) = self.submissions.get(current).and_then(|keys| keys.get(id)) {
                let entry = self.entries.get(current)?.get(*offset)?;
                if entry.position.seq.as_u64() <= through {
                    return Some(entry);
                }
            }
            let record = self.records.get(current)?;
            through = through.min(record.source_seq?.as_u64());
            current = record.source_session_id.as_ref()?;
        }
    }

    /// Validate the whole batch before publishing any key.
    fn index_submissions(
        &mut self,
        session_id: &SessionId,
        events: &[UncommittedStoredEvent],
    ) -> Result<(), SessionStoreError> {
        let base = self.entries.get(session_id).map_or(0, Vec::len);
        let mut additions = BTreeMap::new();
        for (offset, event) in events.iter().enumerate() {
            let Some(id) = native_submission_key(event) else {
                continue;
            };
            if self.native_submission(session_id, id).is_some()
                || additions.insert(id.to_owned(), base + offset).is_some()
            {
                return Err(SessionStoreError::DataRejected {
                    message: "duplicate native submission ID".into(),
                });
            }
        }
        if !additions.is_empty() {
            self.submissions
                .entry(session_id.clone())
                .or_default()
                .extend(additions);
        }
        Ok(())
    }

    fn retire_assignment_claims(&mut self, session_id: &SessionId) {
        self.assignments.retain(|_, slot| {
            if slot.child.as_ref() == Some(session_id) {
                slot.child = None;
                slot.released = true;
            }
            &slot.parent != session_id
        });
    }

    fn create_record(
        &mut self,
        request: CreateSession,
        engine: SessionEngine,
        active_assignments: Option<u64>,
    ) -> Result<SessionRecord, SessionStoreError> {
        if request.delete_after_close_ms == Some(0) {
            return Err(SessionStoreError::InvalidRetention {
                message: "deleteAfterCloseMs must be positive".to_owned(),
            });
        }
        if let Some(origin) = &request.origin {
            if request.delete_after_close_ms.is_some() {
                return Err(SessionStoreError::SessionRetentionOwnedBy {
                    session_id: request.session_id,
                    retention_root_session_id: origin.root_session_id.clone(),
                });
            }
            for session_id in [&origin.parent_session_id, &origin.root_session_id] {
                let owner = self.records.get(session_id).ok_or_else(|| {
                    SessionStoreError::SessionNotFound {
                        session_id: session_id.clone(),
                    }
                })?;
                if owner.lifecycle_status == SessionLifecycleStatus::Closed {
                    return Err(SessionStoreError::SubagentAssignmentConflict {
                        session_id: request.session_id.clone(),
                    });
                }
            }
        }
        if self.records.contains_key(&request.session_id) {
            return Err(SessionStoreError::SessionAlreadyExists {
                session_id: request.session_id,
            });
        }
        if let Some(origin) = &request.origin {
            check_origin_limits(origin, active_assignments)?;
        }
        let retention_root_session_id = request
            .origin
            .as_ref()
            .and_then(|origin| self.records.get(&origin.parent_session_id))
            .map_or_else(
                || request.session_id.clone(),
                |parent| parent.retention_root_session_id.clone(),
            );
        let record = SessionRecord {
            engine,
            revision: 1,
            summary: Default::default(),
            session_id: request.session_id.clone(),
            display_name_source: request
                .display_name
                .as_ref()
                .and(request.display_name_source),
            display_name: request.display_name,
            metadata: request.metadata,
            lifecycle_status: SessionLifecycleStatus::New,
            closed_at_seq: None,
            closed_at_ms: None,
            activity: Default::default(),
            retention_root_session_id,
            delete_after_close_ms: request.delete_after_close_ms,
            delete_at_ms: None,
            lifecycle_controlled: false,
            head: None,
            source_session_id: None,
            source_seq: None,
            origin: request.origin,
            created_at_ms: request.created_at_ms,
            updated_at_ms: request.created_at_ms,
        };
        self.entries.insert(record.session_id.clone(), Vec::new());
        self.records
            .insert(record.session_id.clone(), record.clone());
        Ok(record)
    }
}

#[async_trait]
impl SessionStore for InMemorySessionStore {
    async fn create_session_with_engine(
        &self,
        request: CreateSession,
        engine: SessionEngine,
    ) -> Result<SessionRecord, SessionStoreError> {
        self.inner
            .write()
            .map_err(|_| SessionStoreError::Store {
                message: "session store write lock poisoned".into(),
            })?
            .create_record(request, engine, None)
    }

    async fn reserve_subagent_assignment(
        &self,
        execution_id: &str,
        submission_id: &crate::SubmissionId,
        child: CreateSession,
        engine: SessionEngine,
        existing: bool,
    ) -> Result<SessionRecord, SessionStoreError> {
        let mut inner = self.inner.write().map_err(|_| SessionStoreError::Store {
            message: "session store write lock poisoned".into(),
        })?;
        let denied = || SessionStoreError::SubagentAssignmentConflict {
            session_id: child.session_id.clone(),
        };
        let origin = child.origin.as_ref().ok_or_else(denied)?;
        let parent = origin.parent_session_id.clone();
        let parent_root = origin.root_session_id.clone();
        for id in [&parent, &parent_root] {
            if inner
                .records
                .get(id)
                .is_none_or(|record| record.lifecycle_status == SessionLifecycleStatus::Closed)
            {
                return Err(denied());
            }
        }
        if let Some(prior) = inner.assignments.get(execution_id) {
            // Accepted work cannot start twice, so its retry only finds the child again.
            if prior.released && prior.run_id.is_none()
                || prior.submission_id.as_ref() != Some(submission_id)
                || prior.parent != parent
                || prior.child.as_ref() != Some(&child.session_id)
            {
                return Err(denied());
            }
            return inner
                .records
                .get(&child.session_id)
                .filter(|record| record.accepts_subagent_assignment(origin, engine))
                .cloned()
                .ok_or_else(denied);
        }
        if inner.assignments.values().any(|prior| {
            prior.child.as_ref() == Some(&child.session_id)
                && prior.submission_id.as_ref() == Some(submission_id)
        }) {
            return Err(denied());
        }
        let active = Some(in_memory_active_assignments(
            &inner,
            &origin.root_session_id,
        ));
        let record = if existing {
            let record = inner
                .records
                .get_mut(&child.session_id)
                .filter(|record| record.accepts_subagent_assignment(origin, engine))
                .ok_or_else(denied)?;
            check_origin_limits(origin, active)?;
            if let Some(label) = child.display_name {
                record.rename(Some(label), Some(DisplayNameSource::Agent));
            }
            record.clone()
        } else {
            inner.create_record(child, engine, active)?
        };
        inner.assignments.insert(
            execution_id.to_owned(),
            AssignmentReservation {
                submission_id: Some(submission_id.clone()),
                parent,
                parent_root,
                child: Some(record.session_id.clone()),
                run_id: None,
                released: false,
            },
        );
        Ok(record)
    }

    async fn subagent_assignment_child(
        &self,
        execution_id: &str,
    ) -> Result<Option<SessionId>, SessionStoreError> {
        let inner = self.inner.read().map_err(|_| SessionStoreError::Store {
            message: "session store read lock poisoned".into(),
        })?;
        Ok(inner
            .assignments
            .get(execution_id)
            .filter(|slot| !slot.released || slot.run_id.is_some())
            .and_then(|slot| slot.child.clone()))
    }

    async fn child_has_active_assignment(
        &self,
        child_session_id: &SessionId,
    ) -> Result<bool, SessionStoreError> {
        let inner = self.inner.read().map_err(|_| SessionStoreError::Store {
            message: "session store read lock poisoned".into(),
        })?;
        Ok(inner
            .assignments
            .values()
            .any(|slot| !slot.released && slot.child.as_ref() == Some(child_session_id)))
    }

    async fn release_subagent_assignment(
        &self,
        execution_id: &str,
        parent_session_id: &SessionId,
    ) -> Result<Option<SessionId>, SessionStoreError> {
        let mut inner = self.inner.write().map_err(|_| SessionStoreError::Store {
            message: "session store write lock poisoned".into(),
        })?;
        let Some(parent_root) = inner.records.get(parent_session_id).map(|parent| {
            parent
                .origin
                .as_ref()
                .map_or(&parent.session_id, |origin| &origin.root_session_id)
                .clone()
        }) else {
            return Ok(None);
        };
        let slot = inner
            .assignments
            .entry(execution_id.to_owned())
            .or_insert_with(|| AssignmentReservation {
                submission_id: None,
                parent: parent_session_id.clone(),
                parent_root,
                child: None,
                run_id: None,
                released: true,
            });
        if &slot.parent != parent_session_id {
            return Err(SessionStoreError::SubagentAssignmentConflict {
                session_id: parent_session_id.clone(),
            });
        }
        slot.released = true;
        Ok(slot.child.clone())
    }

    async fn load_session(
        &self,
        session_id: &SessionId,
    ) -> Result<Option<SessionRecord>, SessionStoreError> {
        let inner = self.inner.read().map_err(|_| SessionStoreError::Store {
            message: "session store read lock poisoned".into(),
        })?;
        Ok(inner.records.get(session_id).cloned())
    }

    async fn list_direct_child_ids(
        &self,
        parent: &SessionId,
        after: Option<&SessionId>,
        limit: usize,
    ) -> Result<Vec<SessionId>, SessionStoreError> {
        if limit == 0 {
            return Err(SessionStoreError::InvalidLimit { limit });
        }
        let inner = self.inner.read().map_err(|_| SessionStoreError::Store {
            message: "session store read lock poisoned".into(),
        })?;
        Ok(inner
            .records
            .iter()
            .filter(|(id, record)| {
                after.is_none_or(|cursor| *id > cursor)
                    && record
                        .origin
                        .as_ref()
                        .is_some_and(|origin| &origin.parent_session_id == parent)
            })
            .take(limit)
            .map(|(id, _)| id.clone())
            .collect())
    }

    async fn list_open_children(
        &self,
        parent: &SessionId,
        after: Option<&SessionId>,
        limit: usize,
    ) -> Result<Vec<SessionRecord>, SessionStoreError> {
        if limit == 0 {
            return Err(SessionStoreError::InvalidLimit { limit });
        }
        let inner = self.inner.read().map_err(|_| SessionStoreError::Store {
            message: "session store read lock poisoned".into(),
        })?;
        Ok(inner
            .records
            .values()
            .filter(|record| {
                record.lifecycle_status == SessionLifecycleStatus::Open
                    && after.is_none_or(|cursor| &record.session_id > cursor)
                    && record
                        .origin
                        .as_ref()
                        .is_some_and(|origin| &origin.parent_session_id == parent)
            })
            .take(limit)
            .cloned()
            .collect())
    }

    async fn list_sessions(
        &self,
        request: ListSessions,
    ) -> Result<SessionListPage, SessionStoreError> {
        if request.limit == 0 {
            return Err(SessionStoreError::InvalidLimit { limit: 0 });
        }
        let inner = self.inner.read().map_err(|_| SessionStoreError::Store {
            message: "session store read lock poisoned".into(),
        })?;
        let mut records: Vec<&SessionRecord> = inner.records.values().collect();
        records.sort_by(|left, right| {
            right
                .updated_at_ms
                .cmp(&left.updated_at_ms)
                .then_with(|| right.session_id.cmp(&left.session_id))
        });
        let mut sessions: Vec<SessionRecord> = records
            .into_iter()
            .filter(|record| {
                request.parent.as_ref().is_none_or(|parent| {
                    record
                        .origin
                        .as_ref()
                        .is_some_and(|origin| &origin.parent_session_id == parent)
                })
            })
            .filter(|record| {
                request.closed.is_none_or(|closed| {
                    closed == (record.lifecycle_status == SessionLifecycleStatus::Closed)
                })
            })
            .filter(|record| {
                request
                    .subagent
                    .is_none_or(|subagent| subagent == record.origin.is_some())
            })
            .filter(|record| session_metadata_matches(&record.metadata, &request.metadata))
            .filter(|record| {
                let root = record
                    .origin
                    .as_ref()
                    .map_or(&record.session_id, |origin| &origin.root_session_id);
                let lifecycle_controlled = inner
                    .records
                    .get(root)
                    .map_or(record.lifecycle_controlled, |root| {
                        root.lifecycle_controlled
                    });
                request
                    .lifecycle_controlled
                    .is_none_or(|wanted| lifecycle_controlled == wanted)
                    && (request.trees.is_empty() || request.trees.contains(root))
            })
            .filter(|record| {
                request.cursor.as_ref().is_none_or(|cursor| {
                    (record.updated_at_ms, record.session_id.as_str())
                        < (cursor.updated_at_ms, cursor.session_id.as_str())
                })
            })
            .take(request.limit.saturating_add(1))
            .cloned()
            .collect();
        let next_cursor = (sessions.len() > request.limit).then(|| {
            sessions.truncate(request.limit);
            let last = sessions.last().expect("non-empty page");
            SessionListCursor {
                updated_at_ms: last.updated_at_ms,
                session_id: last.session_id.clone(),
            }
        });
        Ok(SessionListPage {
            sessions,
            next_cursor,
        })
    }

    async fn set_session_display_name(
        &self,
        session_id: &SessionId,
        display_name: Option<String>,
        display_name_source: Option<DisplayNameSource>,
    ) -> Result<SessionRecord, SessionStoreError> {
        let mut inner = self.inner.write().map_err(|_| SessionStoreError::Store {
            message: "session store write lock poisoned".into(),
        })?;
        let record = inner.records.get_mut(session_id).ok_or_else(|| {
            SessionStoreError::SessionNotFound {
                session_id: session_id.clone(),
            }
        })?;
        record.rename(display_name, display_name_source);
        Ok(record.clone())
    }

    async fn set_session_metadata(
        &self,
        session_id: &SessionId,
        metadata: BTreeMap<String, String>,
    ) -> Result<SessionRecord, SessionStoreError> {
        let mut inner = self.inner.write().map_err(|_| SessionStoreError::Store {
            message: "session store write lock poisoned".into(),
        })?;
        let record = inner.records.get_mut(session_id).ok_or_else(|| {
            SessionStoreError::SessionNotFound {
                session_id: session_id.clone(),
            }
        })?;
        if record.metadata != metadata {
            record.revision += 1;
        }
        record.metadata = metadata;
        Ok(record.clone())
    }

    async fn set_session_retention(
        &self,
        session_id: &SessionId,
        delete_after_close_ms: Option<u64>,
    ) -> Result<SessionRecord, SessionStoreError> {
        if delete_after_close_ms == Some(0) {
            return Err(SessionStoreError::InvalidRetention {
                message: "deleteAfterCloseMs must be positive".to_owned(),
            });
        }
        let mut inner = self.inner.write().map_err(|_| SessionStoreError::Store {
            message: "session store write lock poisoned".into(),
        })?;
        let record = inner.records.get_mut(session_id).ok_or_else(|| {
            SessionStoreError::SessionNotFound {
                session_id: session_id.clone(),
            }
        })?;
        if record.retention_root_session_id != *session_id {
            return Err(SessionStoreError::SessionRetentionOwnedBy {
                session_id: session_id.clone(),
                retention_root_session_id: record.retention_root_session_id.clone(),
            });
        }
        if record.delete_after_close_ms == delete_after_close_ms {
            return Ok(record.clone());
        }
        record.revision += 1;
        record.delete_after_close_ms = delete_after_close_ms;
        refresh_delete_at(record);
        let result = record.clone();
        for child in inner.records.values_mut().filter(|child| {
            child.retention_root_session_id == *session_id && child.session_id != *session_id
        }) {
            child.revision += 1;
        }
        Ok(result)
    }

    async fn list_retention_roots_due_for_deletion(
        &self,
        now_ms: u64,
        after: Option<&RetentionRootCursor>,
        limit: usize,
    ) -> Result<Vec<SessionRecord>, SessionStoreError> {
        if limit == 0 {
            return Err(SessionStoreError::InvalidLimit { limit });
        }
        let inner = self.inner.read().map_err(|_| SessionStoreError::Store {
            message: "session store read lock poisoned".into(),
        })?;
        let mut due = inner
            .records
            .values()
            .filter(|record| {
                record.retention_root_session_id == record.session_id
                    && record.lifecycle_status == SessionLifecycleStatus::Closed
                    && record
                        .delete_at_ms
                        .is_some_and(|deadline| deadline <= now_ms)
                    && after.is_none_or(|after| {
                        (record.delete_at_ms.unwrap_or_default(), &record.session_id)
                            > (after.delete_at_ms, &after.session_id)
                    })
            })
            .cloned()
            .collect::<Vec<_>>();
        due.sort_by(|left, right| {
            left.delete_at_ms
                .cmp(&right.delete_at_ms)
                .then_with(|| left.session_id.cmp(&right.session_id))
        });
        due.truncate(limit);
        Ok(due)
    }

    async fn discard_unopened_session(
        &self,
        session_id: &SessionId,
    ) -> Result<bool, SessionStoreError> {
        let mut inner = self.inner.write().map_err(|_| SessionStoreError::Store {
            message: "session store write lock poisoned".into(),
        })?;
        let unopened = inner.records.get(session_id).is_some_and(|record| {
            record.lifecycle_status == SessionLifecycleStatus::New && record.head.is_none()
        });
        let has_children = inner.records.values().any(|record| {
            record
                .origin
                .as_ref()
                .is_some_and(|origin| origin.parent_session_id == *session_id)
                || (record.source_seq.is_some()
                    && record.source_session_id.as_ref() == Some(session_id))
        });
        let discarded = unopened && !has_children;
        if discarded {
            inner.retire_assignment_claims(session_id);
            inner.records.remove(session_id);
            inner.entries.remove(session_id);
            inner.submissions.remove(session_id);
            inner.checkpoints.remove(session_id);
            for clone in inner.records.values_mut().filter(|record| {
                record.source_seq.is_none() && record.source_session_id.as_ref() == Some(session_id)
            }) {
                clone.source_session_id = None;
            }
        }
        Ok(discarded)
    }

    async fn delete_closed_sessions(
        &self,
        request: DeleteClosedSessions,
    ) -> Result<DeleteClosedSessionsResult, SessionStoreError> {
        let mut inner = self.inner.write().map_err(|_| SessionStoreError::Store {
            message: "session store write lock poisoned".into(),
        })?;
        let record = inner
            .records
            .get(&request.session_id)
            .cloned()
            .ok_or_else(|| SessionStoreError::SessionNotFound {
                session_id: request.session_id.clone(),
            })?;
        if record.lifecycle_status != SessionLifecycleStatus::Closed {
            return Err(SessionStoreError::SessionNotClosed {
                session_id: request.session_id,
                lifecycle_status: record.lifecycle_status,
            });
        }
        if let Some(now_ms) = request.due_at_or_before_ms
            && (record.retention_root_session_id != record.session_id
                || !record
                    .delete_at_ms
                    .is_some_and(|deadline| deadline <= now_ms))
        {
            return Err(SessionStoreError::SessionRetentionNotDue {
                session_id: record.session_id,
            });
        }

        let descendants = in_memory_retention_descendants(&inner, &request.session_id);
        if !request.cascade && !descendants.is_empty() {
            return Err(SessionStoreError::SessionHasChildren {
                session_id: request.session_id,
            });
        }
        let mut deleted_session_ids = if request.cascade {
            descendants
        } else {
            Vec::new()
        };
        deleted_session_ids.push(record.session_id.clone());
        for session_id in &deleted_session_ids {
            let candidate = inner
                .records
                .get(session_id)
                .expect("retention descendant exists");
            if candidate.lifecycle_status != SessionLifecycleStatus::Closed {
                return Err(SessionStoreError::SessionTreeNotClosed {
                    session_id: session_id.clone(),
                    lifecycle_status: candidate.lifecycle_status,
                });
            }
        }
        for session_id in &deleted_session_ids {
            inner.retire_assignment_claims(session_id);
            inner.records.remove(session_id);
            inner.entries.remove(session_id);
            inner.submissions.remove(session_id);
            inner.checkpoints.remove(session_id);
        }
        for candidate in inner.records.values_mut() {
            if candidate
                .source_session_id
                .as_ref()
                .is_some_and(|source| deleted_session_ids.contains(source))
            {
                candidate.source_session_id = None;
            }
        }
        Ok(DeleteClosedSessionsResult {
            target: record,
            deleted_session_ids,
        })
    }

    async fn create_cloned_session(
        &self,
        request: CreateClonedSession,
    ) -> Result<SessionRecord, SessionStoreError> {
        let mut inner = self.inner.write().map_err(|_| SessionStoreError::Store {
            message: "session store write lock poisoned".into(),
        })?;
        let source = inner
            .records
            .get(&request.source_session_id)
            .ok_or_else(|| SessionStoreError::SessionNotFound {
                session_id: request.source_session_id.clone(),
            })?;
        source.ensure_branchable()?;
        if inner.records.contains_key(&request.session_id) {
            return Err(SessionStoreError::SessionAlreadyExists {
                session_id: request.session_id,
            });
        }

        let mut record = SessionRecord {
            engine: SessionEngine::Core,
            revision: 1,
            summary: Default::default(),
            metadata: Default::default(),
            session_id: request.session_id.clone(),
            display_name: None,
            display_name_source: None,
            lifecycle_status: SessionLifecycleStatus::New,
            closed_at_seq: None,
            closed_at_ms: None,
            activity: Default::default(),
            retention_root_session_id: request.session_id.clone(),
            delete_after_close_ms: None,
            delete_at_ms: None,
            lifecycle_controlled: false,
            head: None,
            source_session_id: Some(request.source_session_id),
            source_seq: None,
            origin: None,
            created_at_ms: request.created_at_ms,
            updated_at_ms: request.created_at_ms,
        };
        for event in &request.opening_events {
            record.engine.validate_event(event)?;
            super::blob_roots::check_typed_walk_sees_every_ref(&event.event)?;
        }
        inner.index_submissions(&record.session_id, &request.opening_events)?;
        let committed =
            commit_uncommitted_events(&mut record, request.opening_events, self.blobs.as_ref());
        inner.entries.insert(record.session_id.clone(), committed);
        inner
            .records
            .insert(record.session_id.clone(), record.clone());
        Ok(record)
    }

    async fn create_forked_session(
        &self,
        request: CreateForkedSession,
    ) -> Result<SessionRecord, SessionStoreError> {
        let mut inner = self.inner.write().map_err(|_| SessionStoreError::Store {
            message: "session store write lock poisoned".into(),
        })?;
        let source = inner
            .records
            .get(&request.source_session_id)
            .ok_or_else(|| SessionStoreError::SessionNotFound {
                session_id: request.source_session_id.clone(),
            })?;
        source.ensure_branchable()?;
        if inner.records.contains_key(&request.session_id) {
            return Err(SessionStoreError::SessionAlreadyExists {
                session_id: request.session_id,
            });
        }
        validate_in_memory_fork_point(&inner, &request.source_session_id, request.source_seq)?;
        let source = inner
            .records
            .get(&request.source_session_id)
            .expect("validated source session");
        let (lifecycle_status, closed_at_seq) = lifecycle_at_fork(source, request.source_seq);
        let closed_at_ms = closed_at_seq.and(source.closed_at_ms);
        let head = position_from_nonzero_seq(request.source_seq);
        let inherited = effective_entries_up_to(
            &inner,
            &request.source_session_id,
            request.source_seq.as_u64(),
        )?;
        let mut record = SessionRecord {
            engine: SessionEngine::Core,
            revision: 1,
            summary: Default::default(),
            metadata: Default::default(),
            session_id: request.session_id,
            display_name: None,
            display_name_source: None,
            lifecycle_status,
            closed_at_seq,
            closed_at_ms,
            activity: Default::default(),
            retention_root_session_id: source.retention_root_session_id.clone(),
            delete_after_close_ms: None,
            delete_at_ms: None,
            lifecycle_controlled: false,
            head,
            source_session_id: Some(request.source_session_id),
            source_seq: Some(request.source_seq),
            origin: None,
            created_at_ms: request.created_at_ms,
            updated_at_ms: request.created_at_ms,
        };
        for entry in &inherited {
            super::summary::project_summary(&mut record, entry, |message| {
                self.blobs
                    .as_ref()
                    .and_then(|blobs| blobs.summary_text(&message.content.content_ref))
            });
        }
        inner.entries.insert(record.session_id.clone(), Vec::new());
        inner
            .records
            .insert(record.session_id.clone(), record.clone());
        Ok(record)
    }

    async fn safe_fork_seq(&self, session_id: &SessionId) -> Result<EventSeq, SessionStoreError> {
        let inner = self.inner.read().map_err(|_| SessionStoreError::Store {
            message: "session store read lock poisoned".into(),
        })?;
        inner
            .records
            .get(session_id)
            .ok_or_else(|| SessionStoreError::SessionNotFound {
                session_id: session_id.clone(),
            })?
            .ensure_core_fork_history()?;
        let entries = effective_entries(&inner, session_id)?;
        Ok(largest_safe_fork_seq(
            &entries,
            effective_head_u64(&inner, session_id)?,
        ))
    }

    async fn record_execution_failure(
        &self,
        session_id: &SessionId,
        expected_revision: Option<u64>,
        failure: Option<super::summary::ExecutionFailure>,
        at_ms: u64,
    ) -> Result<bool, SessionStoreError> {
        let mut inner = self.inner.write().map_err(|_| SessionStoreError::Store {
            message: "session store write lock poisoned".into(),
        })?;
        let record = inner.records.get_mut(session_id).ok_or_else(|| {
            SessionStoreError::SessionNotFound {
                session_id: session_id.clone(),
            }
        })?;
        if record.lifecycle_status == SessionLifecycleStatus::Closed
            || expected_revision.is_some_and(|rev| rev != record.revision)
        {
            return Ok(false);
        }
        if failure.is_some() && failure == record.summary.execution_failure {
            return Ok(false);
        }
        record.summary.execution_failure = failure;
        record.summary.execution_failure_at_ms = failure.map(|_| at_ms);
        record.revision += 1;
        Ok(true)
    }

    async fn append(
        &self,
        request: AppendSessionEvents,
    ) -> Result<AppendSessionEventsResult, SessionStoreError> {
        let mut inner = self.inner.write().map_err(|_| SessionStoreError::Store {
            message: "session store write lock poisoned".into(),
        })?;
        let stored = inner.records.get(&request.session_id).ok_or_else(|| {
            SessionStoreError::SessionNotFound {
                session_id: request.session_id.clone(),
            }
        })?;
        let actual_head = stored.head.clone();
        if request.expected_head != actual_head {
            return Err(SessionStoreError::ExpectedHeadMismatch {
                session_id: request.session_id,
                expected: request.expected_head,
                actual: actual_head,
            });
        }
        let mut accepted = Vec::new();
        let mut ended = Vec::new();
        for event in &request.events {
            stored.engine.validate_event(event)?;
            match assignment_event(&event.event)? {
                Some(AssignmentEvent::Accepted {
                    run_id,
                    submission_id,
                }) => {
                    let claim = inner.assignments.iter().find(|(_, claim)| {
                        claim.child.as_ref() == Some(&stored.session_id)
                            && claim.submission_id.as_ref() == Some(&submission_id)
                            && !claim.released
                    });
                    let Some((execution_id, _)) = claim else {
                        return Err(SessionStoreError::SubagentAssignmentConflict {
                            session_id: stored.session_id.clone(),
                        });
                    };
                    accepted.push((execution_id.clone(), run_id));
                }
                Some(AssignmentEvent::Ended { run_id }) => ended.push(run_id),
                None => {}
            }
            super::blob_roots::check_typed_walk_sees_every_ref(&event.event)?;
        }

        inner.index_submissions(&request.session_id, &request.events)?;
        let record = inner
            .records
            .get_mut(&request.session_id)
            .expect("validated session record");
        let closed_before = record.closed_at_ms;
        let committed = commit_uncommitted_events(record, request.events, self.blobs.as_ref());
        let closed = closed_before != record.closed_at_ms;
        let closed_root = closed && record.session_id == record.retention_root_session_id;
        if closed_root {
            for child in inner.records.values_mut().filter(|child| {
                child.retention_root_session_id == request.session_id
                    && child.session_id != request.session_id
            }) {
                child.revision += 1;
            }
        }

        for (execution_id, run_id) in accepted {
            if let Some(claim) = inner.assignments.get_mut(&execution_id) {
                claim.run_id = Some(run_id);
            }
        }
        for claim in inner.assignments.values_mut() {
            let target = claim.child.as_ref() == Some(&request.session_id);
            let caller = claim.parent == request.session_id;
            claim.released |= (closed && (target || caller))
                || (target && claim.run_id.is_some_and(|run_id| ended.contains(&run_id)));
        }

        let entries = inner
            .entries
            .get_mut(&request.session_id)
            .expect("session entries exist for record");
        entries.extend(committed.clone());

        Ok(AppendSessionEventsResult { entries: committed })
    }

    async fn read_after(
        &self,
        request: ReadSessionEvents,
    ) -> Result<SessionPage, SessionStoreError> {
        if request.limit == 0 {
            return Err(SessionStoreError::InvalidLimit { limit: 0 });
        }
        let inner = self.inner.read().map_err(|_| SessionStoreError::Store {
            message: "session store read lock poisoned".into(),
        })?;
        let entries = effective_entries(&inner, &request.session_id)?;
        let mut selected = entries
            .iter()
            .filter(|entry| request.after.is_none_or(|after| entry.position.seq > after))
            .take(request.limit.saturating_add(1))
            .cloned()
            .collect::<Vec<_>>();
        let complete = selected.len() <= request.limit;
        if !complete {
            selected.truncate(request.limit);
        }
        let next_after = selected.last().map(|entry| entry.position.seq);
        Ok(SessionPage {
            entries: selected,
            next_after,
            complete,
        })
    }

    async fn read_run_record_entries(
        &self,
        request: ReadRunRecordEntries,
    ) -> Result<Vec<StoredSessionEntry>, SessionStoreError> {
        if request.limit == 0 {
            return Err(SessionStoreError::InvalidLimit { limit: 0 });
        }
        let inner = self.inner.read().map_err(|_| SessionStoreError::Store {
            message: "session store read lock poisoned".into(),
        })?;
        let run_ids = request.run_ids();
        let mut entries = effective_entries(&inner, &request.session_id)?;
        entries.retain(|entry| {
            (event_kind::RUN_RECORD_KINDS.contains(&entry.event.kind.as_str())
                || crate::external::kind::RUN_RECORD_KINDS.contains(&entry.event.kind.as_str()))
                && entry
                    .joins
                    .get("run_id")
                    .and_then(|run_id| run_id.parse::<u64>().ok())
                    .is_some_and(|run_id| run_ids.contains(&run_id))
        });
        Ok(entries)
    }

    async fn native_submission_event(
        &self,
        session_id: &SessionId,
        submission_id: &crate::SubmissionId,
    ) -> Result<Option<crate::CoreAgentEntry>, SessionStoreError> {
        let inner = self.inner.read().map_err(|_| SessionStoreError::Store {
            message: "session store read lock poisoned".into(),
        })?;
        inner
            .native_submission(session_id, submission_id.as_str())
            .map(|entry| {
                CoreAgentCodec
                    .decode_entry(entry)
                    .map_err(|error| SessionStoreError::Store {
                        message: format!("decode native submission receipt: {error}"),
                    })
            })
            .transpose()
    }

    async fn external_submission_event(
        &self,
        session_id: &SessionId,
        submission_id: &crate::SubmissionId,
    ) -> Result<Option<StoredSessionEntry>, SessionStoreError> {
        let inner = self.inner.read().map_err(|_| SessionStoreError::Store {
            message: "session store read lock poisoned".into(),
        })?;
        let entries =
            inner
                .entries
                .get(session_id)
                .ok_or_else(|| SessionStoreError::SessionNotFound {
                    session_id: session_id.clone(),
                })?;
        Ok(entries
            .iter()
            .rev()
            .find(|entry| {
                matches!(
                    entry.event.kind.as_str(),
                    crate::external::kind::RUN_ACCEPTED
                        | crate::external::kind::STEERING_ACCEPTED
                        | crate::external::kind::COMMAND_DISPATCHED
                ) && entry
                    .event
                    .payload
                    .get("submission_id")
                    .and_then(|id| id.as_str())
                    == Some(submission_id.as_str())
            })
            .cloned())
    }

    async fn load_checkpoint(
        &self,
        session_id: &SessionId,
    ) -> Result<Option<SessionCheckpoint>, SessionStoreError> {
        let inner = self.inner.read().map_err(|_| SessionStoreError::Store {
            message: "session store read lock poisoned".into(),
        })?;
        if !inner.records.contains_key(session_id) {
            return Err(SessionStoreError::SessionNotFound {
                session_id: session_id.clone(),
            });
        }
        Ok(inner.checkpoints.get(session_id).cloned())
    }

    async fn advance_checkpoint(
        &self,
        request: AdvanceSessionCheckpoint,
    ) -> Result<bool, SessionStoreError> {
        let mut inner = self.inner.write().map_err(|_| SessionStoreError::Store {
            message: "session store write lock poisoned".into(),
        })?;
        let checkpoint = request.checkpoint;
        if !inner.records.contains_key(&checkpoint.session_id) {
            return Err(SessionStoreError::SessionNotFound {
                session_id: checkpoint.session_id,
            });
        }
        if inner
            .checkpoints
            .get(&checkpoint.session_id)
            .is_some_and(|current| {
                current.through_seq > checkpoint.through_seq
                    || (current.through_seq == checkpoint.through_seq
                        && current.format_version == checkpoint.format_version)
            })
        {
            return Ok(false);
        }
        inner
            .checkpoints
            .insert(checkpoint.session_id.clone(), checkpoint);
        Ok(true)
    }

    async fn head(
        &self,
        session_id: &SessionId,
    ) -> Result<Option<SessionPosition>, SessionStoreError> {
        let inner = self.inner.read().map_err(|_| SessionStoreError::Store {
            message: "session store read lock poisoned".into(),
        })?;
        Ok(inner
            .records
            .get(session_id)
            .and_then(|record| record.head.clone()))
    }
}

/// Slots held in the tree that gave the work.
fn in_memory_active_assignments(
    inner: &InMemorySessionStoreInner,
    root_session_id: &SessionId,
) -> u64 {
    inner
        .assignments
        .values()
        .filter(|slot| !slot.released && &slot.parent_root == root_session_id)
        .count() as u64
}

pub fn largest_safe_fork_seq(entries: &[StoredSessionEntry], head: u64) -> EventSeq {
    let ranges = core_run_ranges(entries);
    let earliest_open = ranges
        .values()
        .filter(|range| range.terminal_seq.is_none())
        .map(|range| range.first_seq)
        .min();
    EventSeq::new(earliest_open.map_or(head, |seq| seq.saturating_sub(1)))
}

/// Compute the latest safe fork point from already reduced state. Hosted
/// callers use their checkpoint-plus-tail state instead of rereading the
/// effective event log merely to locate an open run boundary.
pub fn largest_safe_fork_seq_from_state(state: &crate::CoreAgentState) -> EventSeq {
    let head = state
        .reduced_to
        .as_ref()
        .map_or(0, |position| position.seq.as_u64());
    let earliest_open = state
        .runs
        .active
        .as_ref()
        .map(|run| run.first_seq.as_u64())
        .into_iter()
        .chain(state.runs.queued.iter().map(|run| run.first_seq.as_u64()))
        .min();
    EventSeq::new(earliest_open.map_or(head, |seq| seq.saturating_sub(1)))
}

pub fn validate_fork_point(
    session_id: &SessionId,
    source_seq: EventSeq,
    entries: &[StoredSessionEntry],
    head: u64,
) -> Result<(), SessionStoreError> {
    let source_seq_u64 = source_seq.as_u64();
    if source_seq_u64 > head {
        return Err(SessionStoreError::InvalidForkPoint {
            session_id: session_id.clone(),
            source_seq,
            message: format!("source seq is beyond session head {head}"),
        });
    }
    for range in core_run_ranges(entries).values() {
        let end_exclusive = range.terminal_seq.unwrap_or(head.saturating_add(1));
        if source_seq_u64 >= range.first_seq && source_seq_u64 < end_exclusive {
            return Err(SessionStoreError::InvalidForkPoint {
                session_id: session_id.clone(),
                source_seq,
                message: format!(
                    "seq is inside non-terminal run {} ({}..{})",
                    range.run_id,
                    range.first_seq,
                    range
                        .terminal_seq
                        .map_or_else(|| "head".to_owned(), |seq| seq.to_string())
                ),
            });
        }
    }
    Ok(())
}

#[derive(Clone, Debug)]
struct RunRange {
    run_id: u64,
    first_seq: u64,
    terminal_seq: Option<u64>,
}

fn core_run_ranges(entries: &[StoredSessionEntry]) -> BTreeMap<u64, RunRange> {
    let mut ranges = BTreeMap::new();
    for entry in entries {
        let Some(boundary) = run_boundary(entry) else {
            continue;
        };
        let range = ranges.entry(boundary.run_id).or_insert_with(|| RunRange {
            run_id: boundary.run_id,
            first_seq: entry.position.seq.as_u64(),
            terminal_seq: None,
        });
        range.first_seq = range.first_seq.min(entry.position.seq.as_u64());
        if boundary.terminal {
            range.terminal_seq = Some(entry.position.seq.as_u64());
        }
    }
    ranges
}

#[derive(Clone, Copy, Debug)]
struct RunBoundary {
    run_id: u64,
    terminal: bool,
}

fn run_boundary(entry: &StoredSessionEntry) -> Option<RunBoundary> {
    let run_id = entry
        .joins
        .get("run_id")
        .and_then(|value| value.parse::<u64>().ok())?;
    let terminal = is_terminal_run_entry(entry);
    let is_run = terminal
        || matches!(
            entry.event.kind.as_str(),
            event_kind::RUN_ACCEPTED
                | event_kind::RUN_STARTED
                | event_kind::RUN_PREPARED
                | event_kind::RUN_STEERING_ACCEPTED
                | event_kind::RUN_CANCELLATION_REQUESTED
        );
    is_run.then_some(RunBoundary { run_id, terminal })
}

pub fn is_terminal_run_entry(entry: &StoredSessionEntry) -> bool {
    is_terminal_run_kind(entry.event.kind.as_str())
}

fn is_terminal_run_kind(kind: &str) -> bool {
    matches!(
        kind,
        event_kind::RUN_COMPLETED
            | crate::external::kind::RUN_COMPLETED
            | crate::external::kind::RUN_FAILED
            | crate::external::kind::RUN_CANCELLED
            | crate::external::kind::RUN_INTERRUPTED
            | event_kind::RUN_FAILED
            | event_kind::RUN_CANCELLED
            | event_kind::RUN_FORCE_CANCELLED
            | event_kind::RUN_QUEUED_CANCELLED
    )
}

fn commit_uncommitted_events(
    record: &mut SessionRecord,
    events: Vec<UncommittedStoredEvent>,
    blobs: Option<&super::InMemoryBlobStore>,
) -> Vec<StoredSessionEntry> {
    let mut committed = Vec::with_capacity(events.len());
    for event in events {
        let next_seq = EventSeq::new(
            record
                .head
                .as_ref()
                .map_or(1, |position| position.seq.as_u64().saturating_add(1)),
        );
        let position = SessionPosition { seq: next_seq };
        let entry = StoredSessionEntry {
            position: position.clone(),
            observed_at_ms: event.observed_at_ms,
            joins: event.joins,
            event: event.event,
        };
        super::summary::project_summary(record, &entry, |message| {
            blobs.and_then(|blobs| blobs.summary_text(&message.content.content_ref))
        });
        record.head = Some(position);
        record.updated_at_ms = entry.observed_at_ms;
        committed.push(entry);
    }
    committed
}

pub fn apply_lifecycle_projection(record: &mut SessionRecord, entry: &StoredSessionEntry) {
    match entry.event.kind.as_str() {
        event_kind::LIFECYCLE_OPENED | crate::external::kind::OPENED => {
            record.lifecycle_status = SessionLifecycleStatus::Open;
        }
        event_kind::LIFECYCLE_CLOSED | crate::external::kind::CLOSED => {
            record.lifecycle_status = SessionLifecycleStatus::Closed;
            record.closed_at_seq = Some(entry.position.seq);
            record.closed_at_ms = Some(entry.observed_at_ms);
            record.activity = SessionActivity::Idle;
            refresh_delete_at(record);
        }
        // Activity follows the run: working from its start, waiting while it
        // is parked on approvals, working again once it leaves that park, idle
        // once it ends. A park that also held a batch ends when the batch unparks.
        event_kind::RUN_STARTED => record.activity = SessionActivity::Working,
        event_kind::INTERACTION_RUN_PARKED => record.activity = SessionActivity::Waiting,
        event_kind::INTERACTION_RUN_UNPARKED
        | event_kind::TURN_STARTED
        | event_kind::TURN_GENERATION_REQUESTED
        | event_kind::TOOL_CALL_STARTED
        | event_kind::TOOL_BATCH_UNPARKED
            if record.activity == SessionActivity::Waiting =>
        {
            record.activity = SessionActivity::Working;
        }
        event_kind::RUN_COMPLETED
        | event_kind::RUN_FAILED
        | event_kind::RUN_CANCELLED
        | event_kind::RUN_FORCE_CANCELLED => record.activity = SessionActivity::Idle,
        event_kind::WORKFLOW_TOOL_CONFIG_DECLARED_BINDINGS_ADMITTED => {
            if matches!(
                CoreAgentCodec.decode_event(&entry.event),
                Ok(CoreAgentEvent::WorkflowToolConfig(
                    WorkflowToolConfigEvent::DeclaredBindingsAdmitted {
                        lifecycle_controller: Some(_),
                        ..
                    }
                ))
            ) {
                record.lifecycle_controlled = true;
            }
        }
        _ => {}
    }
}

fn refresh_delete_at(record: &mut SessionRecord) {
    record.delete_at_ms = if record.retention_root_session_id == record.session_id {
        record
            .closed_at_ms
            .zip(record.delete_after_close_ms)
            .map(|(closed_at_ms, duration_ms)| closed_at_ms.saturating_add(duration_ms))
    } else {
        None
    };
}

fn in_memory_retention_descendants(
    inner: &InMemorySessionStoreInner,
    session_id: &SessionId,
) -> Vec<SessionId> {
    let mut descendants = Vec::new();
    let mut pending = vec![session_id.clone()];
    while let Some(parent) = pending.pop() {
        let children = inner
            .records
            .values()
            .filter(|candidate| {
                candidate
                    .origin
                    .as_ref()
                    .is_some_and(|origin| origin.parent_session_id == parent)
                    || (candidate.source_seq.is_some()
                        && candidate.source_session_id.as_ref() == Some(&parent))
            })
            .map(|candidate| candidate.session_id.clone())
            .collect::<Vec<_>>();
        for child in children {
            if !descendants.contains(&child) {
                pending.push(child.clone());
                descendants.push(child);
            }
        }
    }
    // Children appear before parents when removed in reverse discovery order.
    descendants.reverse();
    descendants
}

pub fn lifecycle_at_fork(
    source: &SessionRecord,
    source_seq: EventSeq,
) -> (SessionLifecycleStatus, Option<EventSeq>) {
    if source_seq.as_u64() == 0 {
        return (SessionLifecycleStatus::New, None);
    }
    if let Some(closed_at_seq) = source.closed_at_seq
        && closed_at_seq <= source_seq
    {
        return (SessionLifecycleStatus::Closed, Some(closed_at_seq));
    }
    (SessionLifecycleStatus::Open, None)
}

fn effective_head_u64(
    inner: &InMemorySessionStoreInner,
    session_id: &SessionId,
) -> Result<u64, SessionStoreError> {
    inner
        .records
        .get(session_id)
        .ok_or_else(|| SessionStoreError::SessionNotFound {
            session_id: session_id.clone(),
        })
        .map(|record| record.head.as_ref().map_or(0, |head| head.seq.as_u64()))
}

fn effective_entries(
    inner: &InMemorySessionStoreInner,
    session_id: &SessionId,
) -> Result<Vec<StoredSessionEntry>, SessionStoreError> {
    let head = effective_head_u64(inner, session_id)?;
    effective_entries_up_to(inner, session_id, head)
}

fn effective_entries_up_to(
    inner: &InMemorySessionStoreInner,
    session_id: &SessionId,
    max_seq: u64,
) -> Result<Vec<StoredSessionEntry>, SessionStoreError> {
    let record =
        inner
            .records
            .get(session_id)
            .ok_or_else(|| SessionStoreError::SessionNotFound {
                session_id: session_id.clone(),
            })?;

    if let (Some(source_session_id), Some(source_seq)) =
        (&record.source_session_id, record.source_seq)
    {
        let branch_seq = source_seq.as_u64();
        if max_seq <= branch_seq {
            return effective_entries_up_to(inner, source_session_id, max_seq);
        }
        let mut entries = effective_entries_up_to(inner, source_session_id, branch_seq)?;
        entries.extend(local_entries_up_to(inner, session_id, branch_seq, max_seq)?);
        return Ok(entries);
    }

    local_entries_up_to(inner, session_id, 0, max_seq)
}

fn local_entries_up_to(
    inner: &InMemorySessionStoreInner,
    session_id: &SessionId,
    after: u64,
    max_seq: u64,
) -> Result<Vec<StoredSessionEntry>, SessionStoreError> {
    let entries =
        inner
            .entries
            .get(session_id)
            .ok_or_else(|| SessionStoreError::SessionNotFound {
                session_id: session_id.clone(),
            })?;
    Ok(entries
        .iter()
        .filter(|entry| {
            let seq = entry.position.seq.as_u64();
            seq > after && seq <= max_seq
        })
        .cloned()
        .collect())
}

fn validate_in_memory_fork_point(
    inner: &InMemorySessionStoreInner,
    source_session_id: &SessionId,
    source_seq: EventSeq,
) -> Result<(), SessionStoreError> {
    let entries = effective_entries(inner, source_session_id)?;
    validate_fork_point(
        source_session_id,
        source_seq,
        &entries,
        effective_head_u64(inner, source_session_id)?,
    )
}

fn position_from_nonzero_seq(seq: EventSeq) -> Option<SessionPosition> {
    (seq.as_u64() > 0).then_some(SessionPosition { seq })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::StoredJoins;

    fn encoded_event(
        at_ms: u64,
        joins: crate::CoreAgentJoins,
        event: CoreAgentEvent,
    ) -> UncommittedStoredEvent {
        CoreAgentCodec
            .encode_uncommitted(&crate::UncommittedCoreAgentEvent {
                observed_at_ms: at_ms,
                joins,
                event,
            })
            .expect("encode event")
    }

    /// A real event of the kind a projection branches on. Stores decode what they
    /// append, so a fixture cannot stand in with an empty payload.
    fn event_of_kind(kind: &str) -> CoreAgentEvent {
        use crate::{CoreAgentLifecycleEvent, InteractionEvent, RunEvent, RunId};
        let run_id = RunId::new(1);
        match kind {
            event_kind::LIFECYCLE_OPENED => {
                CoreAgentEvent::Lifecycle(CoreAgentLifecycleEvent::Opened {
                    origin: Default::default(),
                    config: crate::SessionConfig::new(crate::ModelSelection {
                        api_kind: crate::ProviderApiKind::OpenAiResponses,
                        provider_id: "openai".to_owned(),
                        model: "gpt-test".to_owned(),
                    }),
                })
            }
            event_kind::LIFECYCLE_CLOSED => {
                CoreAgentEvent::Lifecycle(CoreAgentLifecycleEvent::Closed)
            }
            event_kind::RUN_ACCEPTED => {
                CoreAgentEvent::Run(RunEvent::Accepted(crate::AcceptedRunEvent {
                    run_id,
                    submission_id: None,
                    source: crate::RunSource::Input { input: Vec::new() },
                    run_config: Default::default(),
                    model_facts: Default::default(),
                    prepare_at_start: false,
                    config_revision: 0,
                    notify_on_terminal: Vec::new(),
                    requested_by: None,
                }))
            }
            event_kind::RUN_STARTED => CoreAgentEvent::Run(RunEvent::Started { run_id }),
            event_kind::RUN_CANCELLED => CoreAgentEvent::Run(RunEvent::Cancelled { run_id }),
            event_kind::INTERACTION_REQUESTED => {
                CoreAgentEvent::Interaction(InteractionEvent::Requested {
                    interaction: crate::InteractionRequest {
                        interaction_id: crate::InteractionId::new("interaction_1"),
                        run_id,
                        kind: crate::InteractionKind::Approval,
                        fields: Vec::new(),
                        subject: crate::InteractionSubject::McpToolCall {
                            server_id: "server".to_owned(),
                            server_label: "server".to_owned(),
                            tool_name: "tool".to_owned(),
                            arguments_ref: crate::BlobRef::from_bytes(b"{}"),
                        },
                        continuation: crate::InteractionContinuation::ProviderMcp {
                            provider_request_id: "request".to_owned(),
                        },
                    },
                })
            }
            event_kind::INTERACTION_RUN_PARKED => {
                CoreAgentEvent::Interaction(InteractionEvent::RunParked { run_id })
            }
            event_kind::INTERACTION_RUN_UNPARKED => {
                CoreAgentEvent::Interaction(InteractionEvent::RunUnparked { run_id })
            }
            event_kind::INTERACTION_RESPONDED => {
                CoreAgentEvent::Interaction(InteractionEvent::Responded {
                    interaction_id: crate::InteractionId::new("interaction_1"),
                    run_id,
                    action: crate::InteractionAction::Accept,
                    values: Default::default(),
                    note: None,
                    responded_by: None,
                })
            }
            other => panic!("no fixture for event kind {other}"),
        }
    }

    fn test_event(at_ms: u64, kind: &'static str) -> UncommittedStoredEvent {
        encoded_event(at_ms, Default::default(), event_of_kind(kind))
    }

    /// A real event with no effect on any projection.
    fn filler_event(at_ms: u64) -> UncommittedStoredEvent {
        encoded_event(
            at_ms,
            Default::default(),
            CoreAgentEvent::Environment(crate::EnvironmentEvent::ActiveEnvironmentCleared),
        )
    }

    fn lifecycle_opened_event(at_ms: u64) -> UncommittedStoredEvent {
        test_event(at_ms, event_kind::LIFECYCLE_OPENED)
    }

    fn declared_bindings_event(
        at_ms: u64,
        lifecycle_controller: Option<crate::WorkflowEndpointRef>,
    ) -> UncommittedStoredEvent {
        CoreAgentCodec
            .encode_uncommitted(&crate::UncommittedCoreAgentEvent {
                observed_at_ms: at_ms,
                joins: crate::CoreAgentJoins::default(),
                event: CoreAgentEvent::WorkflowToolConfig(
                    WorkflowToolConfigEvent::DeclaredBindingsAdmitted {
                        session_universe_id: uuid::Uuid::from_u128(1),
                        declaration_version: 1,
                        lifecycle_controller,
                        creation_fingerprint: "test-creation-fingerprint".to_owned(),
                        bindings: Vec::new(),
                    },
                ),
            })
            .expect("encode declared bindings event")
    }

    fn lifecycle_closed_event(at_ms: u64) -> UncommittedStoredEvent {
        test_event(at_ms, event_kind::LIFECYCLE_CLOSED)
    }

    fn run_event(at_ms: u64, kind: &'static str) -> UncommittedStoredEvent {
        encoded_event(
            at_ms,
            crate::CoreAgentJoins {
                run_id: Some(crate::RunId::new(1)),
                ..Default::default()
            },
            event_of_kind(kind),
        )
    }

    #[tokio::test(flavor = "current_thread")]
    async fn in_memory_store_refuses_what_a_store_could_not_read_or_retain() {
        let store = InMemorySessionStore::new();
        let session_id = SessionId::new("session-a");
        store
            .create_session(CreateSession {
                metadata: Default::default(),
                session_id: session_id.clone(),
                display_name: None,
                display_name_source: None,
                origin: None,
                delete_after_close_ms: None,
                created_at_ms: 1,
            })
            .await
            .expect("create session");
        let mut undecodable = filler_event(10);
        undecodable.event = crate::session::StoredEvent::new(
            "lightspeed.test.event",
            1,
            serde_json::Value::Object(Default::default()),
        );
        let mut plain_string_ref = filler_event(10);
        plain_string_ref.event.payload["held"] =
            serde_json::json!(crate::BlobRef::from_bytes(b"blob").to_string());
        for event in [undecodable, plain_string_ref] {
            let error = store
                .append(AppendSessionEvents {
                    session_id: session_id.clone(),
                    expected_head: None,
                    events: vec![event],
                })
                .await
                .expect_err("refused");
            assert!(error.is_data_rejection(), "{error}");
        }
        assert_eq!(store.head(&session_id).await.expect("head"), None);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn in_memory_session_store_assigns_session_local_sequences() {
        let store = InMemorySessionStore::new();
        let session_id = SessionId::new("session-a");
        store
            .create_session(CreateSession {
                metadata: Default::default(),
                session_id: session_id.clone(),
                display_name: None,
                display_name_source: None,
                origin: None,
                delete_after_close_ms: None,
                created_at_ms: 1,
            })
            .await
            .expect("create session");

        let result = store
            .append(AppendSessionEvents {
                session_id: session_id.clone(),
                expected_head: None,
                events: vec![filler_event(10), filler_event(11)],
            })
            .await
            .expect("append");

        assert_eq!(result.entries[0].position.seq, EventSeq::new(1));
        assert_eq!(result.entries[1].position.seq, EventSeq::new(2));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn in_memory_checkpoint_pointer_never_regresses() {
        let store = InMemorySessionStore::new();
        let session_id = SessionId::new("checkpoint-pointer");
        store
            .create_session(CreateSession {
                metadata: Default::default(),
                session_id: session_id.clone(),
                display_name: None,
                display_name_source: None,
                origin: None,
                delete_after_close_ms: None,
                created_at_ms: 1,
            })
            .await
            .expect("create session");
        let checkpoint = |through_seq| AdvanceSessionCheckpoint {
            checkpoint: SessionCheckpoint {
                session_id: session_id.clone(),
                through_seq: EventSeq::new(through_seq),
                format_version: 1,
                state_ref: BlobRef::from_bytes(format!("state-{through_seq}").as_bytes()),
                lineage_source_session_id: None,
                lineage_source_seq: None,
                byte_len: 1,
                created_at_ms: through_seq,
            },
        };

        assert!(
            store
                .advance_checkpoint(checkpoint(2))
                .await
                .expect("advance")
        );
        assert!(
            !store
                .advance_checkpoint(checkpoint(1))
                .await
                .expect("reject stale")
        );
        assert_eq!(
            store
                .load_checkpoint(&session_id)
                .await
                .expect("load")
                .expect("checkpoint")
                .through_seq,
            EventSeq::new(2)
        );
    }

    /// A version bump rejects a checkpoint at the session's head. The replay that follows
    /// reaches the same sequence, and has to replace the pointer or every load replays.
    #[tokio::test(flavor = "current_thread")]
    async fn checkpoint_of_another_format_is_replaced_at_the_same_sequence() {
        let store = InMemorySessionStore::new();
        let session_id = SessionId::new("format-heal");
        store
            .create_session(CreateSession {
                metadata: Default::default(),
                session_id: session_id.clone(),
                display_name: None,
                display_name_source: None,
                origin: None,
                delete_after_close_ms: None,
                created_at_ms: 1,
            })
            .await
            .expect("create session");
        let checkpoint = |format_version, state: &[u8]| AdvanceSessionCheckpoint {
            checkpoint: SessionCheckpoint {
                session_id: session_id.clone(),
                through_seq: EventSeq::new(4),
                format_version,
                state_ref: BlobRef::from_bytes(state),
                lineage_source_session_id: None,
                lineage_source_seq: None,
                byte_len: 1,
                created_at_ms: 1,
            },
        };

        assert!(
            store
                .advance_checkpoint(checkpoint(1, b"old"))
                .await
                .unwrap()
        );
        assert!(
            !store
                .advance_checkpoint(checkpoint(1, b"same"))
                .await
                .unwrap(),
            "the same format at the same sequence changes nothing"
        );
        assert!(
            store
                .advance_checkpoint(checkpoint(2, b"new"))
                .await
                .unwrap()
        );
        let stored = store.load_checkpoint(&session_id).await.unwrap().unwrap();
        assert_eq!(stored.format_version, 2);
        assert_eq!(stored.state_ref, BlobRef::from_bytes(b"new"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn in_memory_session_store_lists_newest_first_with_keyset_cursor() {
        let store = InMemorySessionStore::new();
        for (name, created_at_ms) in [("session-a", 10), ("session-b", 20), ("session-c", 20)] {
            store
                .create_session(CreateSession {
                    metadata: Default::default(),
                    session_id: SessionId::new(name),
                    display_name: Some(format!("Session {name}")),
                    display_name_source: None,
                    origin: None,
                    delete_after_close_ms: None,
                    created_at_ms,
                })
                .await
                .expect("create session");
        }

        let first = store
            .list_sessions(ListSessions {
                limit: 2,
                ..Default::default()
            })
            .await
            .expect("first page");
        assert_eq!(
            first
                .sessions
                .iter()
                .map(|record| record.session_id.as_str())
                .collect::<Vec<_>>(),
            vec!["session-c", "session-b"]
        );
        let cursor = first.next_cursor.expect("more rows remain");

        let second = store
            .list_sessions(ListSessions {
                cursor: Some(cursor),
                limit: 2,
                ..Default::default()
            })
            .await
            .expect("second page");
        assert_eq!(
            second
                .sessions
                .iter()
                .map(|record| record.session_id.as_str())
                .collect::<Vec<_>>(),
            vec!["session-a"]
        );
        assert_eq!(
            second.sessions[0].display_name.as_deref(),
            Some("Session session-a")
        );
        assert!(second.next_cursor.is_none());

        close_session(&store, "session-c").await;
        let without_closed = store
            .list_sessions(ListSessions {
                limit: 1,
                closed: Some(false),
                ..Default::default()
            })
            .await
            .expect("list without closed sessions");
        assert_eq!(
            without_closed.sessions[0].session_id.as_str(),
            "session-b",
            "lifecycle filtering happens before the page limit"
        );
        assert!(without_closed.next_cursor.is_some());
        let only_closed = store
            .list_sessions(ListSessions {
                limit: 10,
                closed: Some(true),
                ..Default::default()
            })
            .await
            .expect("list closed sessions");
        assert_eq!(only_closed.sessions.len(), 1);
        assert_eq!(only_closed.sessions[0].session_id.as_str(), "session-c");

        assert!(matches!(
            store
                .list_sessions(ListSessions {
                    limit: 0,
                    ..Default::default()
                })
                .await,
            Err(SessionStoreError::InvalidLimit { limit: 0 })
        ));
    }

    fn subagent_origin(
        parent: &str,
        root: &str,
        depth: u32,
        limits: SubagentLimits,
    ) -> SessionOrigin {
        SessionOrigin {
            kind: SessionOriginKind::Subagent,
            parent_session_id: SessionId::new(parent),
            parent_run_id: 1,
            root_session_id: SessionId::new(root),
            depth,
            invocation_id: format!("wti:sha256:{}", "a".repeat(64)),
            agent: SubagentOriginAgent::Profile {
                profile_id: "reviewer".to_owned(),
                profile_revision: 1,
            },
            limits,
        }
    }

    #[test]
    fn existing_profile_origin_json_retains_its_wire_shape() {
        let limits = SubagentLimits::default();
        let stored = serde_json::json!({
            "kind": "subagent", "parent_session_id": "parent", "parent_run_id": 1,
            "root_session_id": "root", "depth": 2, "invocation_id": "invocation",
            "profile_id": "reviewer", "profile_revision": 3, "limits": limits
        });
        let origin: SessionOrigin = serde_json::from_value(stored.clone()).unwrap();
        assert_eq!(
            origin.agent,
            SubagentOriginAgent::Profile {
                profile_id: "reviewer".into(),
                profile_revision: 3
            }
        );
        assert_eq!(serde_json::to_value(origin).unwrap(), stored);
    }

    #[test]
    fn stored_named_external_child_keeps_its_environment_binding() {
        let binding = serde_json::json!({"environment_id": "dev", "agent_id": "codex"});
        let mut stored = binding.clone();
        stored["name"] = serde_json::json!("reviewer");
        let origin: SubagentOriginAgent =
            serde_json::from_value(serde_json::json!({"external": stored})).unwrap();
        assert_eq!(origin.name(), "codex");
        assert_eq!(
            serde_json::to_value(origin).unwrap(),
            serde_json::json!({"external": binding})
        );
    }

    async fn create_delegated(
        store: &InMemorySessionStore,
        session_id: &str,
        origin: SessionOrigin,
    ) -> Result<SessionRecord, SessionStoreError> {
        store
            .create_session(CreateSession {
                metadata: Default::default(),
                session_id: SessionId::new(session_id),
                display_name: None,
                display_name_source: None,
                origin: Some(origin),
                delete_after_close_ms: None,
                created_at_ms: 1,
            })
            .await
    }

    async fn close_session(store: &InMemorySessionStore, session_id: &str) {
        store
            .append(AppendSessionEvents {
                session_id: SessionId::new(session_id),
                expected_head: None,
                events: vec![lifecycle_opened_event(10), lifecycle_closed_event(11)],
            })
            .await
            .expect("close session");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn both_engines_reject_a_late_admission_after_assignment_release() {
        let store = InMemorySessionStore::new();
        let root = SessionId::new("parent");
        let parent = CreateSession {
            session_id: root.clone(),
            display_name: None,
            display_name_source: None,
            metadata: Default::default(),
            origin: None,
            delete_after_close_ms: None,
            created_at_ms: 1,
        };
        store.create_session(parent.clone()).await.unwrap();
        for engine in [SessionEngine::Core, SessionEngine::External] {
            let child_id = SessionId::new(engine.as_str());
            let child = CreateSession {
                session_id: child_id.clone(),
                origin: Some(subagent_origin(
                    root.as_str(),
                    root.as_str(),
                    1,
                    SubagentLimits::default(),
                )),
                ..parent.clone()
            };
            let id = crate::SubmissionId::new("subagent_run_1");
            store
                .reserve_subagent_assignment(engine.as_str(), &id, child, engine, false)
                .await
                .unwrap();
            store
                .release_subagent_assignment(engine.as_str(), &root)
                .await
                .unwrap();
            let acceptance = |id| {
                let source = crate::RunSource::Input { input: vec![] };
                match engine {
                    SessionEngine::Core => encoded_event(
                        2,
                        Default::default(),
                        CoreAgentEvent::Run(crate::RunEvent::Accepted(crate::AcceptedRunEvent {
                            run_id: crate::RunId::new(1),
                            submission_id: Some(id),
                            source,
                            run_config: Default::default(),
                            model_facts: Default::default(),
                            prepare_at_start: false,
                            config_revision: 0,
                            notify_on_terminal: Vec::new(),
                            requested_by: None,
                        })),
                    ),
                    SessionEngine::External => crate::external::ExternalEvent::RunAccepted {
                        steering_target: None,
                        run_id: 1,
                        submission_id: Some(id),
                        source,
                        notify_on_terminal: vec![],
                        requested_by: None,
                    }
                    .uncommitted(2)
                    .unwrap(),
                }
            };
            let append = |id| {
                store.append(AppendSessionEvents {
                    session_id: child_id.clone(),
                    expected_head: None,
                    events: vec![acceptance(id)],
                })
            };
            let error = append(id).await.expect_err("assignment was released");
            assert!(matches!(
                error,
                SessionStoreError::SubagentAssignmentConflict { .. }
            ));
            assert!(error.is_data_rejection());
            assert!(matches!(
                append(crate::SubmissionId::new("subagent_run_unknown")).await,
                Err(SessionStoreError::SubagentAssignmentConflict { .. })
            ));
            append(crate::SubmissionId::new("user-run"))
                .await
                .expect("ordinary child admission remains available");
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn busy_child_relabels_only_on_a_new_matching_assignment() {
        let store = InMemorySessionStore::new();
        let root = CreateSession {
            session_id: SessionId::new("root"),
            display_name: None,
            display_name_source: Some(DisplayNameSource::System),
            metadata: Default::default(),
            origin: None,
            delete_after_close_ms: None,
            created_at_ms: 1,
        };
        let created = store.create_session(root.clone()).await.unwrap();
        assert_eq!(created.display_name_source, None);
        for engine in [SessionEngine::Core, SessionEngine::External] {
            let mut origin = subagent_origin("root", "root", 1, SubagentLimits::default());
            if engine == SessionEngine::External {
                origin.agent = SubagentOriginAgent::External {
                    external: crate::SubagentExternalConfig {
                        environment_id: "dev".into(),
                        agent_id: "reviewer".into(),
                    },
                };
            }
            let child = CreateSession {
                session_id: SessionId::new(engine.as_str()),
                origin: Some(origin),
                display_name: Some("Original".into()),
                display_name_source: Some(DisplayNameSource::System),
                ..root.clone()
            };
            let reserve = async |key: &str, request: CreateSession| {
                let execution = format!("{}-{key}", engine.as_str());
                store
                    .reserve_subagent_assignment(
                        &execution,
                        &crate::SubmissionId::new(key),
                        request,
                        engine,
                        key != "spawn",
                    )
                    .await
            };
            reserve("spawn", child.clone()).await.unwrap();
            let user = store
                .set_session_display_name(
                    &child.session_id,
                    Some("User label".into()),
                    Some(DisplayNameSource::User),
                )
                .await
                .unwrap();
            let mut wrong = child.clone();
            wrong.origin.as_mut().unwrap().agent = SubagentOriginAgent::Profile {
                profile_id: "another".into(),
                profile_revision: 1,
            };
            assert!(matches!(
                reserve("wrong", wrong).await,
                Err(SessionStoreError::SubagentAssignmentConflict { .. })
            ));
            let unchanged = reserve(
                "preserve",
                CreateSession {
                    display_name: None,
                    display_name_source: None,
                    ..child.clone()
                },
            )
            .await
            .unwrap();
            assert_eq!(unchanged, user);
            let renamed = reserve(
                "queued",
                CreateSession {
                    display_name: Some("Queued work".into()),
                    display_name_source: Some(DisplayNameSource::Agent),
                    ..child.clone()
                },
            )
            .await
            .unwrap();
            assert_eq!(renamed.display_name.as_deref(), Some("Queued work"));
            assert_eq!(renamed.display_name_source, Some(DisplayNameSource::Agent));
            assert_eq!(renamed.revision, user.revision + 1);
            assert_eq!(reserve("spawn", child).await.unwrap(), renamed);
            for key in ["spawn", "preserve", "queued"] {
                store
                    .release_subagent_assignment(
                        &format!("{}-{key}", engine.as_str()),
                        &root.session_id,
                    )
                    .await
                    .unwrap();
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn assignment_retry_reuses_slot_and_release_fences_late_claims() {
        let store = InMemorySessionStore::new();
        let root = SessionId::new("root");
        let mut child = CreateSession {
            session_id: root.clone(),
            display_name: None,
            display_name_source: None,
            metadata: Default::default(),
            origin: None,
            delete_after_close_ms: None,
            created_at_ms: 1,
        };
        store
            .create_session(child.clone())
            .await
            .expect("create parent");
        child.session_id = SessionId::new("reviewer");
        child.origin = Some(subagent_origin(
            "root",
            "root",
            1,
            SubagentLimits {
                max_concurrent: 1,
                ..Default::default()
            },
        ));
        child.display_name = Some("Reviewer".into());
        child.display_name_source = Some(DisplayNameSource::System);
        for _ in 0..2 {
            store
                .reserve_subagent_assignment(
                    "first",
                    &crate::SubmissionId::new("first"),
                    child.clone(),
                    SessionEngine::Core,
                    false,
                )
                .await
                .expect("idempotent creation");
        }
        let user = store
            .set_session_display_name(
                &child.session_id,
                Some("My reviewer".into()),
                Some(DisplayNameSource::User),
            )
            .await
            .unwrap();
        child.display_name = Some("Rollback reviewer".into());
        child.display_name_source = Some(DisplayNameSource::Agent);
        assert!(matches!(
            store
                .reserve_subagent_assignment(
                    "second",
                    &crate::SubmissionId::new("second"),
                    child.clone(),
                    SessionEngine::Core,
                    true
                )
                .await,
            Err(SessionStoreError::OriginLimitExceeded {
                limit: SessionOriginLimit::MaxConcurrent,
                ..
            })
        ));
        for _ in 0..2 {
            assert_eq!(
                store
                    .release_subagent_assignment("first", &root)
                    .await
                    .unwrap(),
                Some(child.session_id.clone())
            );
        }
        assert!(matches!(
            store
                .reserve_subagent_assignment(
                    "first",
                    &crate::SubmissionId::new("first"),
                    child.clone(),
                    SessionEngine::Core,
                    false
                )
                .await,
            Err(SessionStoreError::SubagentAssignmentConflict { .. })
        ));
        assert_eq!(
            store
                .release_subagent_assignment("cancelled-before-prepare", &root)
                .await
                .unwrap(),
            None
        );
        assert!(matches!(
            store
                .reserve_subagent_assignment(
                    "cancelled-before-prepare",
                    &crate::SubmissionId::new("cancelled-before-prepare"),
                    child.clone(),
                    SessionEngine::Core,
                    true
                )
                .await,
            Err(SessionStoreError::SubagentAssignmentConflict { .. })
        ));
        assert_eq!(
            store.load_session(&child.session_id).await.unwrap(),
            Some(user.clone())
        );
        let assigned = store
            .reserve_subagent_assignment(
                "second",
                &crate::SubmissionId::new("second"),
                child.clone(),
                SessionEngine::Core,
                true,
            )
            .await
            .expect("follow up");
        assert_eq!(assigned.display_name, child.display_name);
        assert_eq!(assigned.display_name_source, Some(DisplayNameSource::Agent));
        assert_eq!(assigned.revision, user.revision + 1);
        let latest = store
            .set_session_display_name(
                &child.session_id,
                Some("My choice".into()),
                Some(DisplayNameSource::User),
            )
            .await
            .unwrap();
        let replay = store
            .reserve_subagent_assignment(
                "second",
                &crate::SubmissionId::new("second"),
                child.clone(),
                SessionEngine::Core,
                true,
            )
            .await
            .unwrap();
        assert_eq!(replay, latest);
        assert_eq!(
            store.subagent_assignment_child("second").await.unwrap(),
            Some(child.session_id.clone())
        );

        close_session(&store, root.as_str()).await;
        assert!(matches!(
            store.create_session(child.clone()).await,
            Err(SessionStoreError::SubagentAssignmentConflict { .. })
        ));
        assert!(matches!(
            store
                .reserve_subagent_assignment(
                    "second",
                    &crate::SubmissionId::new("second"),
                    child.clone(),
                    SessionEngine::Core,
                    true
                )
                .await,
            Err(SessionStoreError::SubagentAssignmentConflict { .. })
        ));
        let grandchild = subagent_origin(
            child.session_id.as_str(),
            root.as_str(),
            2,
            SubagentLimits::default(),
        );
        assert!(matches!(
            create_delegated(&store, "new-grandchild", grandchild).await,
            Err(SessionStoreError::SubagentAssignmentConflict { .. })
        ));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn active_assignments_share_capacity_across_the_entire_tree() {
        let store = InMemorySessionStore::new();
        let root = SessionId::new("root");
        let spec = CreateSession {
            session_id: root.clone(),
            display_name: None,
            display_name_source: None,
            metadata: Default::default(),
            origin: None,
            delete_after_close_ms: None,
            created_at_ms: 1,
        };
        store.create_session(spec.clone()).await.unwrap();
        let limits = SubagentLimits {
            max_concurrent: 2,
            ..Default::default()
        };
        let child = |id: &str, parent: &str, depth| CreateSession {
            session_id: SessionId::new(id),
            origin: Some(subagent_origin(parent, "root", depth, limits)),
            ..spec.clone()
        };
        let assign = async |id: &str, spec: CreateSession, existing| {
            store
                .reserve_subagent_assignment(
                    id,
                    &crate::SubmissionId::new(id),
                    spec,
                    SessionEngine::Core,
                    existing,
                )
                .await
        };
        assign("review", child("reviewer", "root", 1), false)
            .await
            .unwrap();
        assign("research", child("researcher", "reviewer", 2), false)
            .await
            .unwrap();

        let idle = child("editor", "root", 1);
        store
            .create_session(idle.clone())
            .await
            .expect("creating an idle child needs no slot");
        let err = assign("edit", idle.clone(), true)
            .await
            .expect_err("the two active assignments fill the tree");
        assert_eq!(
            err,
            SessionStoreError::OriginLimitExceeded {
                root_session_id: root.clone(),
                limit: SessionOriginLimit::MaxConcurrent,
                max: 2,
                actual: 2,
            }
        );
        store
            .release_subagent_assignment("research", &SessionId::new("reviewer"))
            .await
            .unwrap();
        assign("edit", idle, true)
            .await
            .expect("released assignment frees capacity while the child stays open");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_closed_child_frees_a_slot_its_assignment_never_released() {
        let store = InMemorySessionStore::new();
        let root = SessionId::new("root");
        let spec = CreateSession {
            session_id: root.clone(),
            display_name: None,
            display_name_source: None,
            metadata: Default::default(),
            origin: None,
            delete_after_close_ms: None,
            created_at_ms: 1,
        };
        store.create_session(spec.clone()).await.unwrap();
        let limits = SubagentLimits {
            max_concurrent: 1,
            ..Default::default()
        };
        let child = |id: &str| CreateSession {
            session_id: SessionId::new(id),
            origin: Some(subagent_origin("root", "root", 1, limits)),
            ..spec.clone()
        };
        let assign = async |id: &str, spec: CreateSession| {
            store
                .reserve_subagent_assignment(
                    id,
                    &crate::SubmissionId::new(id),
                    spec,
                    SessionEngine::Core,
                    false,
                )
                .await
        };
        assign("orphaned", child("orphan")).await.unwrap();
        assert!(
            store
                .child_has_active_assignment(&SessionId::new("orphan"))
                .await
                .unwrap()
        );
        assert!(matches!(
            assign("next", child("next")).await,
            Err(SessionStoreError::OriginLimitExceeded { .. })
        ));
        close_session(&store, "orphan").await;
        assign("next", child("next"))
            .await
            .expect("the closed child holds no slot");
        for id in ["orphan", "root"] {
            assert!(
                !store
                    .child_has_active_assignment(&SessionId::new(id))
                    .await
                    .unwrap()
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn the_end_of_a_run_releases_its_assignment_and_a_retry_still_finds_it() {
        let store = InMemorySessionStore::new();
        let root = SessionId::new("root");
        let spec = CreateSession {
            session_id: root.clone(),
            display_name: None,
            display_name_source: None,
            metadata: Default::default(),
            origin: None,
            delete_after_close_ms: None,
            created_at_ms: 1,
        };
        store.create_session(spec.clone()).await.unwrap();
        let child = CreateSession {
            session_id: SessionId::new("worker"),
            origin: Some(subagent_origin(
                "root",
                "root",
                1,
                SubagentLimits::default(),
            )),
            ..spec
        };
        let assign = async |execution: &str, existing| {
            store
                .reserve_subagent_assignment(
                    execution,
                    &crate::SubmissionId::new(format!("subagent_run_{execution}")),
                    child.clone(),
                    SessionEngine::Core,
                    existing,
                )
                .await
        };
        let append = async |event| {
            store
                .append(AppendSessionEvents {
                    session_id: child.session_id.clone(),
                    expected_head: store.head(&child.session_id).await.unwrap(),
                    events: vec![encoded_event(
                        2,
                        Default::default(),
                        CoreAgentEvent::Run(event),
                    )],
                })
                .await
        };
        let accepted = |run: u64, id: String| {
            crate::RunEvent::Accepted(crate::AcceptedRunEvent {
                run_id: crate::RunId::new(run),
                submission_id: Some(crate::SubmissionId::new(id)),
                source: crate::RunSource::Input { input: vec![] },
                run_config: Default::default(),
                model_facts: Default::default(),
                prepare_at_start: false,
                config_revision: 0,
                notify_on_terminal: Vec::new(),
                requested_by: None,
            })
        };
        let active = async || {
            store
                .child_has_active_assignment(&child.session_id)
                .await
                .unwrap()
        };

        assign("work", false).await.unwrap();
        append(accepted(1, "user-run".into())).await.unwrap();
        append(accepted(2, "subagent_run_work".into()))
            .await
            .unwrap();
        append(crate::RunEvent::QueuedCancelled {
            run_id: crate::RunId::new(1),
            requested_by: None,
        })
        .await
        .unwrap();
        assert!(active().await, "another run ended");
        append(crate::RunEvent::QueuedCancelled {
            run_id: crate::RunId::new(2),
            requested_by: None,
        })
        .await
        .unwrap();
        assert!(!active().await);

        // The execution may learn of the end late, or retry its start.
        assign("work", false).await.expect("the work was accepted");
        assert_eq!(
            store.subagent_assignment_child("work").await.unwrap(),
            Some(child.session_id.clone())
        );
        assert!(!active().await);
        assert_eq!(
            store
                .release_subagent_assignment("work", &root)
                .await
                .unwrap(),
            Some(child.session_id.clone())
        );

        // A closed caller gives up what it has given.
        assign("late", true).await.unwrap();
        close_session(&store, "root").await;
        assert!(!active().await);
        assert!(matches!(
            append(accepted(3, "subagent_run_late".into())).await,
            Err(SessionStoreError::SubagentAssignmentConflict { .. })
        ));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn in_memory_session_store_refuses_delegation_past_max_depth() {
        let store = InMemorySessionStore::new();
        store
            .create_session(CreateSession {
                metadata: Default::default(),
                session_id: SessionId::new("root"),
                display_name: None,
                display_name_source: None,
                origin: None,
                delete_after_close_ms: None,
                created_at_ms: 1,
            })
            .await
            .expect("create root");
        let limits = SubagentLimits {
            max_depth: 1,
            ..SubagentLimits::default()
        };
        create_delegated(&store, "child", subagent_origin("root", "root", 1, limits))
            .await
            .expect("depth-1 child");
        let too_deep = create_delegated(
            &store,
            "grandchild",
            subagent_origin("child", "root", 2, limits),
        )
        .await
        .expect_err("depth-2 child");
        assert_eq!(
            too_deep,
            SessionStoreError::OriginLimitExceeded {
                root_session_id: SessionId::new("root"),
                limit: SessionOriginLimit::MaxDepth,
                max: 1,
                actual: 2,
            }
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn creating_an_existing_child_reports_its_identity() {
        let store = InMemorySessionStore::new();
        store
            .create_session(CreateSession {
                metadata: Default::default(),
                session_id: SessionId::new("root"),
                display_name: None,
                display_name_source: None,
                origin: None,
                delete_after_close_ms: None,
                created_at_ms: 1,
            })
            .await
            .expect("root");
        let limits = SubagentLimits::default();
        create_delegated(&store, "child", subagent_origin("root", "root", 1, limits))
            .await
            .expect("create child");
        assert_eq!(
            create_delegated(&store, "child", subagent_origin("root", "root", 1, limits)).await,
            Err(SessionStoreError::SessionAlreadyExists {
                session_id: SessionId::new("child"),
            })
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn discarding_removes_only_a_session_that_never_opened() {
        let store = InMemorySessionStore::new();
        store
            .create_session(CreateSession {
                metadata: Default::default(),
                session_id: SessionId::new("root"),
                display_name: None,
                display_name_source: None,
                origin: None,
                delete_after_close_ms: None,
                created_at_ms: 1,
            })
            .await
            .expect("root");
        let limits = SubagentLimits {
            max_concurrent: 1,
            ..SubagentLimits::default()
        };
        create_delegated(&store, "child", subagent_origin("root", "root", 1, limits))
            .await
            .expect("create unopened session");
        assert!(
            store
                .discard_unopened_session(&SessionId::new("child"))
                .await
                .expect("discard")
        );
        assert_eq!(
            store
                .load_session(&SessionId::new("child"))
                .await
                .expect("load"),
            None
        );
        // A missing row is already discarded.
        create_delegated(&store, "next", subagent_origin("root", "root", 1, limits))
            .await
            .expect("create another child");
        assert!(
            !store
                .discard_unopened_session(&SessionId::new("child"))
                .await
                .expect("discard a missing row")
        );

        store
            .append(AppendSessionEvents {
                session_id: SessionId::new("root"),
                expected_head: None,
                events: vec![lifecycle_opened_event(2)],
            })
            .await
            .expect("open root");
        assert!(
            !store
                .discard_unopened_session(&SessionId::new("root"))
                .await
                .expect("an opened session stays")
        );
        assert!(
            store
                .load_session(&SessionId::new("root"))
                .await
                .expect("load")
                .is_some()
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn due_retention_roots_page_in_deadline_order_past_a_cursor() {
        let store = InMemorySessionStore::new();
        for (id, closed_at_ms) in [("late", 30), ("first", 10), ("second", 10)] {
            store
                .create_session(CreateSession {
                    metadata: Default::default(),
                    session_id: SessionId::new(id),
                    display_name: None,
                    display_name_source: None,
                    origin: None,
                    delete_after_close_ms: Some(5),
                    created_at_ms: 1,
                })
                .await
                .expect("root");
            store
                .append(AppendSessionEvents {
                    session_id: SessionId::new(id),
                    expected_head: None,
                    events: vec![
                        lifecycle_opened_event(closed_at_ms - 1),
                        lifecycle_closed_event(closed_at_ms),
                    ],
                })
                .await
                .expect("close root");
        }
        let ids = |records: Vec<SessionRecord>| {
            records
                .into_iter()
                .map(|record| record.session_id.as_str().to_owned())
                .collect::<Vec<_>>()
        };
        let first = store
            .list_retention_roots_due_for_deletion(100, None, 2)
            .await
            .expect("first page");
        let after = RetentionRootCursor {
            delete_at_ms: first[1].delete_at_ms.expect("due root"),
            session_id: first[1].session_id.clone(),
        };
        assert_eq!(ids(first), ["first", "second"]);
        assert_eq!(
            ids(store
                .list_retention_roots_due_for_deletion(100, Some(&after), 2)
                .await
                .expect("second page")),
            ["late"]
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn in_memory_session_store_requires_the_parent_and_root_of_a_delegated_session() {
        let store = InMemorySessionStore::new();
        store
            .create_session(CreateSession {
                metadata: Default::default(),
                session_id: SessionId::new("root"),
                display_name: None,
                display_name_source: None,
                origin: None,
                delete_after_close_ms: None,
                created_at_ms: 1,
            })
            .await
            .expect("create root");
        let missing_parent = create_delegated(
            &store,
            "child",
            subagent_origin("ghost", "root", 1, SubagentLimits::default()),
        )
        .await
        .expect_err("missing parent");
        assert_eq!(
            missing_parent,
            SessionStoreError::SessionNotFound {
                session_id: SessionId::new("ghost"),
            }
        );
        let missing_root = create_delegated(
            &store,
            "child",
            subagent_origin("root", "ghost-root", 1, SubagentLimits::default()),
        )
        .await
        .expect_err("missing root");
        assert_eq!(
            missing_root,
            SessionStoreError::SessionNotFound {
                session_id: SessionId::new("ghost-root"),
            }
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn in_memory_session_store_lists_by_root_and_by_parent() {
        let store = InMemorySessionStore::new();
        for root in ["root-a", "root-b"] {
            store
                .create_session(CreateSession {
                    metadata: Default::default(),
                    session_id: SessionId::new(root),
                    display_name: None,
                    display_name_source: None,
                    origin: None,
                    delete_after_close_ms: None,
                    created_at_ms: 1,
                })
                .await
                .expect("create root");
        }
        let limits = SubagentLimits::default();
        create_delegated(
            &store,
            "a-child",
            subagent_origin("root-a", "root-a", 1, limits),
        )
        .await
        .expect("a child");
        create_delegated(
            &store,
            "a-grandchild",
            subagent_origin("a-child", "root-a", 2, limits),
        )
        .await
        .expect("a grandchild");
        create_delegated(
            &store,
            "b-child",
            subagent_origin("root-b", "root-b", 1, limits),
        )
        .await
        .expect("b child");

        let ids = |page: SessionListPage| {
            let mut ids = page
                .sessions
                .iter()
                .map(|record| record.session_id.as_str().to_owned())
                .collect::<Vec<_>>();
            ids.sort();
            ids
        };
        let under_a = store
            .list_sessions(ListSessions {
                limit: 10,
                trees: vec![SessionId::new("root-a")],
                subagent: Some(true),
                ..Default::default()
            })
            .await
            .expect("list by root");
        assert_eq!(ids(under_a), vec!["a-child", "a-grandchild"]);
        let children_of_a = store
            .list_sessions(ListSessions {
                limit: 10,
                parent: Some(SessionId::new("root-a")),
                ..Default::default()
            })
            .await
            .expect("list by parent");
        assert_eq!(ids(children_of_a), vec!["a-child"]);
        let everything = store
            .list_sessions(ListSessions {
                limit: 10,
                ..Default::default()
            })
            .await
            .expect("list all");
        assert_eq!(everything.sessions.len(), 5);
        let roots = store
            .list_sessions(ListSessions {
                limit: 10,
                subagent: Some(false),
                ..Default::default()
            })
            .await
            .expect("list roots");
        assert_eq!(ids(roots), vec!["root-a", "root-b"]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn in_memory_session_store_sets_metadata_and_filters_by_containment() {
        let store = InMemorySessionStore::new();
        let labelled = SessionId::new("labelled");
        let other = SessionId::new("other");
        let job = BTreeMap::from([
            ("source".to_owned(), "harbor".to_owned()),
            ("job".to_owned(), "nightly".to_owned()),
        ]);
        store
            .create_session(CreateSession {
                session_id: labelled.clone(),
                display_name: None,
                display_name_source: None,
                metadata: job.clone(),
                origin: None,
                delete_after_close_ms: None,
                created_at_ms: 10,
            })
            .await
            .expect("create labelled");
        store
            .create_session(CreateSession {
                session_id: other.clone(),
                display_name: None,
                display_name_source: None,
                metadata: BTreeMap::from([("source".to_owned(), "bot".to_owned())]),
                origin: None,
                delete_after_close_ms: None,
                created_at_ms: 20,
            })
            .await
            .expect("create other");

        let list = |metadata: BTreeMap<String, String>| ListSessions {
            limit: 10,
            metadata,
            ..Default::default()
        };
        let by_job = store
            .list_sessions(list(BTreeMap::from([(
                "job".to_owned(),
                "nightly".to_owned(),
            )])))
            .await
            .expect("list by job");
        assert_eq!(by_job.sessions.len(), 1);
        assert_eq!(by_job.sessions[0].session_id, labelled);
        assert_eq!(by_job.sessions[0].metadata, job);

        // Two pairs require both; a missing key matches nothing.
        let both = store
            .list_sessions(list(BTreeMap::from([
                ("source".to_owned(), "harbor".to_owned()),
                ("job".to_owned(), "nightly".to_owned()),
            ])))
            .await
            .expect("list by both");
        assert_eq!(both.sessions.len(), 1);
        let by_present_key = store
            .list_sessions(list(BTreeMap::from([("job".to_owned(), String::new())])))
            .await
            .expect("list by present key");
        assert_eq!(by_present_key.sessions.len(), 1);
        assert_eq!(by_present_key.sessions[0].session_id, labelled);
        let missing_present_key = store
            .list_sessions(list(BTreeMap::from([("trial".to_owned(), String::new())])))
            .await
            .expect("list by missing present key");
        assert!(missing_present_key.sessions.is_empty());
        let missing = store
            .list_sessions(list(BTreeMap::from([("trial".to_owned(), "1".to_owned())])))
            .await
            .expect("list by missing key");
        assert!(missing.sessions.is_empty());
        let all = store
            .list_sessions(list(BTreeMap::new()))
            .await
            .expect("list all");
        assert_eq!(all.sessions.len(), 2);

        // Put replaces the whole map without touching updated_at_ms.
        let replaced = store
            .set_session_metadata(
                &labelled,
                BTreeMap::from([("owner".to_owned(), "lukas".to_owned())]),
            )
            .await
            .expect("set metadata");
        assert_eq!(
            replaced.metadata,
            BTreeMap::from([("owner".to_owned(), "lukas".to_owned())])
        );
        assert_eq!(replaced.updated_at_ms, 10);
        let by_job_after = store
            .list_sessions(list(BTreeMap::from([(
                "job".to_owned(),
                "nightly".to_owned(),
            )])))
            .await
            .expect("list by job after put");
        assert!(by_job_after.sessions.is_empty());
        assert!(matches!(
            store
                .set_session_metadata(&SessionId::new("missing"), BTreeMap::new())
                .await,
            Err(SessionStoreError::SessionNotFound { .. })
        ));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn in_memory_session_store_sets_and_clears_display_name() {
        let store = InMemorySessionStore::new();
        let session_id = SessionId::new("session-a");
        let created = store
            .create_session(CreateSession {
                metadata: Default::default(),
                session_id: session_id.clone(),
                display_name: Some("Family chat".into()),
                display_name_source: Some(DisplayNameSource::System),
                origin: None,
                delete_after_close_ms: None,
                created_at_ms: 1,
            })
            .await
            .expect("create session");

        assert_eq!(created.display_name_source, Some(DisplayNameSource::System));
        let mut legacy = serde_json::to_value(&created).unwrap();
        assert_eq!(legacy["display_name_source"], "system");
        legacy
            .as_object_mut()
            .unwrap()
            .remove("display_name_source");
        let legacy: SessionRecord = serde_json::from_value(legacy).unwrap();
        assert_eq!(legacy.display_name_source, None);

        let named = store
            .set_session_display_name(
                &session_id,
                created.display_name.clone(),
                Some(DisplayNameSource::User),
            )
            .await
            .expect("set display name");
        assert_eq!(named.display_name.as_deref(), Some("Family chat"));
        assert_eq!(named.display_name_source, Some(DisplayNameSource::User));
        assert_eq!(named.revision, created.revision + 1);
        let same = store
            .set_session_display_name(
                &session_id,
                named.display_name.clone(),
                named.display_name_source,
            )
            .await
            .unwrap();
        assert_eq!(same, named);
        assert_eq!(named.updated_at_ms, 1, "rename must not count as activity");

        let cleared = store
            .set_session_display_name(&session_id, None, Some(DisplayNameSource::User))
            .await
            .expect("clear display name");
        assert_eq!(cleared.display_name, None);
        assert_eq!(cleared.display_name_source, None);

        assert!(matches!(
            store
                .set_session_display_name(&SessionId::new("missing"), None, None)
                .await,
            Err(SessionStoreError::SessionNotFound { .. })
        ));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn lists_filter_controlled_work_and_whole_trees_by_their_root() {
        let store = InMemorySessionStore::new();
        let create = |id: &'static str, parent: Option<&'static str>| {
            let store = store.clone();
            async move {
                store
                    .create_session(CreateSession {
                        metadata: Default::default(),
                        session_id: SessionId::new(id),
                        display_name: None,
                        display_name_source: None,
                        origin: parent.map(|parent| SessionOrigin {
                            kind: SessionOriginKind::Subagent,
                            parent_session_id: SessionId::new(parent),
                            parent_run_id: 1,
                            root_session_id: SessionId::new(parent),
                            depth: 1,
                            invocation_id: format!("call-{id}"),
                            agent: SubagentOriginAgent::Profile {
                                profile_id: "child".into(),
                                profile_revision: 1,
                            },
                            limits: SubagentLimits::default(),
                        }),
                        delete_after_close_ms: None,
                        created_at_ms: 1,
                    })
                    .await
                    .expect("create");
            }
        };
        create("controlled", None).await;
        create("controlled-child", Some("controlled")).await;
        create("plain", None).await;
        store
            .append(AppendSessionEvents {
                session_id: SessionId::new("controlled"),
                expected_head: None,
                events: vec![
                    lifecycle_opened_event(10),
                    declared_bindings_event(
                        11,
                        Some(crate::WorkflowEndpointRef {
                            workflow_id: "controller".to_owned(),
                            workflow_kind: "controllerWorkflowV1".to_owned(),
                        }),
                    ),
                ],
            })
            .await
            .expect("admit declaration");
        let list = |lifecycle_controlled: Option<bool>, trees: Vec<SessionId>| {
            let store = store.clone();
            async move {
                let mut ids = store
                    .list_sessions(ListSessions {
                        limit: 10,
                        lifecycle_controlled,
                        trees,
                        ..Default::default()
                    })
                    .await
                    .expect("list")
                    .sessions
                    .into_iter()
                    .map(|record| record.session_id.as_str().to_owned())
                    .collect::<Vec<_>>();
                ids.sort();
                ids
            }
        };
        assert_eq!(list(Some(false), Vec::new()).await, ["plain"]);
        assert_eq!(
            list(Some(true), Vec::new()).await,
            ["controlled", "controlled-child"]
        );
        assert_eq!(
            list(None, vec![SessionId::new("controlled")]).await,
            ["controlled", "controlled-child"]
        );
        assert_eq!(list(None, Vec::new()).await.len(), 3);
    }

    /// The projections read a kind from the stored envelope, so this encodes the
    /// real events: the arm a codec change moves is the arm these assertions see.
    fn encoded_run_event(
        at_ms: u64,
        run_id: crate::RunId,
        event: CoreAgentEvent,
    ) -> UncommittedStoredEvent {
        encoded_event(
            at_ms,
            crate::CoreAgentJoins {
                run_id: Some(run_id),
                ..Default::default()
            },
            event,
        )
    }

    #[tokio::test(flavor = "current_thread")]
    async fn run_record_entries_are_read_by_run_id_across_a_fork() {
        use crate::{RunEvent, RunId};

        let run = |at_ms, run_id, event| encoded_run_event(at_ms, RunId::new(run_id), event);
        let started = |run_id| {
            CoreAgentEvent::Run(RunEvent::Started {
                run_id: RunId::new(run_id),
            })
        };
        let cancelled = |run_id| {
            CoreAgentEvent::Run(RunEvent::Cancelled {
                run_id: RunId::new(run_id),
            })
        };
        let store = InMemorySessionStore::new();
        let root = SessionId::new("root");
        store
            .create_session(CreateSession {
                metadata: Default::default(),
                session_id: root.clone(),
                display_name: None,
                display_name_source: None,
                origin: None,
                delete_after_close_ms: None,
                created_at_ms: 1,
            })
            .await
            .expect("create root");
        store
            .append(AppendSessionEvents {
                session_id: root.clone(),
                expected_head: None,
                events: vec![
                    run(1, 1, started(1)),
                    run(2, 1, cancelled(1)),
                    // Same run, not one of the kinds a record is built from.
                    run(
                        3,
                        2,
                        CoreAgentEvent::Run(RunEvent::CancellationRequested {
                            run_id: RunId::new(2),
                            requested_by: None,
                        }),
                    ),
                    run(4, 2, started(2)),
                    filler_event(5),
                    run(6, 2, cancelled(2)),
                    // Past the fork point, so the child never sees this.
                    run(7, 3, started(3)),
                ],
            })
            .await
            .expect("append root");
        let fork = SessionId::new("fork");
        store
            .create_forked_session(CreateForkedSession {
                source_session_id: root,
                session_id: fork.clone(),
                source_seq: EventSeq::new(6),
                created_at_ms: 8,
            })
            .await
            .expect("fork");
        store
            .append(AppendSessionEvents {
                session_id: fork.clone(),
                expected_head: Some(SessionPosition {
                    seq: EventSeq::new(6),
                }),
                events: vec![run(9, 3, started(3)), run(10, 3, cancelled(3))],
            })
            .await
            .expect("append fork");

        let read = |before, limit| {
            let store = store.clone();
            let session_id = fork.clone();
            async move {
                store
                    .read_run_record_entries(ReadRunRecordEntries {
                        session_id,
                        before: RunId::new(before),
                        limit,
                    })
                    .await
                    .map(|entries| {
                        entries
                            .iter()
                            .map(|entry| entry.observed_at_ms)
                            .collect::<Vec<_>>()
                    })
            }
        };
        assert_eq!(read(4, 2).await.unwrap(), vec![4, 6, 9, 10]);
        assert_eq!(read(2, 1).await.unwrap(), vec![1, 2]);
        assert_eq!(read(4, 100).await.unwrap(), vec![1, 2, 4, 6, 9, 10]);
        assert_eq!(read(1, 5).await.unwrap(), Vec::<u64>::new());
        assert!(matches!(
            read(4, 0).await,
            Err(SessionStoreError::InvalidLimit { limit: 0 })
        ));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn encoded_events_drive_activity_and_run_boundaries() {
        use crate::{
            InteractionEvent, RunEvent, RunFailure, RunFailureKind, RunId, ToolEvent, TurnEvent,
        };

        let run_id = RunId::new(1);
        let turn_id = crate::TurnId::new(1);
        let batch_id = crate::ToolBatchId::new(1);
        let started = || CoreAgentEvent::Run(RunEvent::Started { run_id });
        let parked = || CoreAgentEvent::Interaction(InteractionEvent::RunParked { run_id });

        let store = InMemorySessionStore::new();
        let session = SessionId::new("session");
        store
            .create_session(CreateSession {
                metadata: Default::default(),
                session_id: session.clone(),
                display_name: None,
                display_name_source: None,
                origin: None,
                delete_after_close_ms: None,
                created_at_ms: 1,
            })
            .await
            .expect("create session");
        let append = async |event: CoreAgentEvent| {
            let expected_head = store.head(&session).await.expect("head");
            let result = store
                .append(AppendSessionEvents {
                    session_id: session.clone(),
                    expected_head,
                    events: vec![encoded_run_event(10, run_id, event)],
                })
                .await
                .expect("append");
            let activity = store
                .load_session(&session)
                .await
                .expect("load")
                .expect("exists")
                .activity;
            (result.entries.into_iter().next().expect("entry"), activity)
        };

        assert_eq!(append(started()).await.1, SessionActivity::Working);
        for resuming in [
            CoreAgentEvent::Interaction(InteractionEvent::RunUnparked { run_id }),
            CoreAgentEvent::Turn(TurnEvent::Started { turn_id, run_id }),
            CoreAgentEvent::Turn(TurnEvent::GenerationRequested { turn_id, run_id }),
            CoreAgentEvent::Tool(ToolEvent::CallStarted {
                run_id,
                turn_id,
                batch_id,
                call_id: crate::ToolCallId::new("call"),
                tool_name: crate::ToolName::new("tool"),
                arguments_ref: crate::BlobRef::from_bytes(b"{}"),
            }),
            CoreAgentEvent::Tool(ToolEvent::BatchUnparked {
                run_id,
                turn_id,
                batch_id,
            }),
        ] {
            assert_eq!(append(parked()).await.1, SessionActivity::Waiting);
            assert_eq!(append(resuming).await.1, SessionActivity::Working);
        }

        for ending in [
            CoreAgentEvent::Run(RunEvent::Completed {
                run_id,
                output: None,
            }),
            CoreAgentEvent::Run(RunEvent::Failed {
                run_id,
                failure: RunFailure {
                    kind: RunFailureKind::ModelFailure,
                    message_ref: None,
                    entry_ids: Vec::new(),
                },
            }),
            CoreAgentEvent::Run(RunEvent::Cancelled { run_id }),
            CoreAgentEvent::Run(RunEvent::ForceCancelled { run_id }),
        ] {
            assert_eq!(append(started()).await.1, SessionActivity::Working);
            let (entry, activity) = append(ending).await;
            assert!(is_terminal_run_entry(&entry));
            assert_eq!(activity, SessionActivity::Idle);
        }
        let (queued_cancelled, activity) = append(CoreAgentEvent::Run(RunEvent::QueuedCancelled {
            run_id,
            requested_by: None,
        }))
        .await;
        assert!(is_terminal_run_entry(&queued_cancelled));
        assert_eq!(activity, SessionActivity::Idle);

        // Each of these opens a run on its own, so a fork inside it is refused.
        for opening in [
            CoreAgentEvent::Run(RunEvent::Accepted(crate::AcceptedRunEvent {
                run_id,
                submission_id: None,
                source: crate::RunSource::Input { input: Vec::new() },
                run_config: Default::default(),
                model_facts: Default::default(),
                prepare_at_start: false,
                config_revision: 0,
                notify_on_terminal: Vec::new(),
                requested_by: None,
            })),
            started(),
            CoreAgentEvent::Run(RunEvent::SteeringAccepted {
                run_id,
                steering_id: crate::SteeringId::new(1),
                submission_id: crate::SubmissionId::new("steer-1"),
                input: Vec::new(),
                requested_by: None,
            }),
            CoreAgentEvent::Run(RunEvent::CancellationRequested {
                run_id,
                requested_by: None,
            }),
        ] {
            let entry = StoredSessionEntry {
                position: SessionPosition {
                    seq: EventSeq::new(1),
                },
                observed_at_ms: 10,
                joins: StoredJoins::from([("run_id".to_owned(), "1".to_owned())]),
                event: CoreAgentCodec.encode_event(&opening).expect("encode event"),
            };
            assert!(matches!(
                validate_fork_point(&session, EventSeq::new(1), &[entry], 1),
                Err(SessionStoreError::InvalidForkPoint { .. })
            ));
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn activity_projection_follows_the_run_and_its_approval_park() {
        let store = InMemorySessionStore::new();
        let session = SessionId::new("session");
        store
            .create_session(CreateSession {
                metadata: Default::default(),
                session_id: session.clone(),
                display_name: None,
                display_name_source: None,
                origin: None,
                delete_after_close_ms: None,
                created_at_ms: 1,
            })
            .await
            .expect("create session");
        async fn step(
            store: &InMemorySessionStore,
            session: &SessionId,
            kinds: &[&'static str],
        ) -> SessionRecord {
            let expected_head = store
                .load_session(session)
                .await
                .expect("load")
                .expect("exists")
                .head;
            let events = kinds
                .iter()
                .enumerate()
                .map(|(index, kind)| test_event(10 + index as u64, kind))
                .collect();
            store
                .append(AppendSessionEvents {
                    session_id: session.clone(),
                    expected_head,
                    events,
                })
                .await
                .expect("append");
            store
                .load_session(session)
                .await
                .expect("load")
                .expect("exists")
        }
        let activity = |record: SessionRecord| record.activity;
        let record = step(
            &store,
            &session,
            &[event_kind::LIFECYCLE_OPENED, event_kind::RUN_ACCEPTED],
        )
        .await;
        assert_eq!(
            activity(record),
            SessionActivity::Idle,
            "a queued run is not work yet"
        );
        let record = step(&store, &session, &[event_kind::RUN_STARTED]).await;
        assert_eq!(activity(record), SessionActivity::Working);
        let record = step(
            &store,
            &session,
            &[
                event_kind::INTERACTION_REQUESTED,
                event_kind::INTERACTION_REQUESTED,
                event_kind::INTERACTION_RUN_PARKED,
            ],
        )
        .await;
        assert_eq!(activity(record), SessionActivity::Waiting);
        let record = step(&store, &session, &[event_kind::INTERACTION_RESPONDED]).await;
        assert_eq!(
            activity(record),
            SessionActivity::Waiting,
            "one approval still pending"
        );
        let record = step(
            &store,
            &session,
            &[
                event_kind::INTERACTION_RESPONDED,
                event_kind::INTERACTION_RUN_UNPARKED,
            ],
        )
        .await;
        assert_eq!(
            activity(record),
            SessionActivity::Working,
            "an approved call may run for minutes with no further event"
        );
        let record = step(&store, &session, &[event_kind::RUN_CANCELLED]).await;
        assert_eq!(activity(record), SessionActivity::Idle);
        let record = step(
            &store,
            &session,
            &[event_kind::RUN_STARTED, event_kind::LIFECYCLE_CLOSED],
        )
        .await;
        assert_eq!(
            activity(record),
            SessionActivity::Idle,
            "a closed session is idle"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn lifecycle_projection_drives_forks_and_closed_only_deletion() {
        let store = InMemorySessionStore::new();
        let parent = SessionId::new("parent");
        store
            .create_session(CreateSession {
                metadata: Default::default(),
                session_id: parent.clone(),
                display_name: None,
                display_name_source: None,
                origin: None,
                delete_after_close_ms: None,
                created_at_ms: 1,
            })
            .await
            .expect("create parent");

        let not_closed = store
            .delete_closed_session(&parent)
            .await
            .expect_err("new session cannot be deleted");
        assert!(matches!(
            not_closed,
            SessionStoreError::SessionNotClosed {
                lifecycle_status: SessionLifecycleStatus::New,
                ..
            }
        ));

        store
            .append(AppendSessionEvents {
                session_id: parent.clone(),
                expected_head: None,
                events: vec![
                    lifecycle_opened_event(10),
                    filler_event(11),
                    lifecycle_closed_event(12),
                ],
            })
            .await
            .expect("close parent");
        let parent_record = store
            .load_session(&parent)
            .await
            .expect("load parent")
            .expect("parent exists");
        assert_eq!(
            parent_record.lifecycle_status,
            SessionLifecycleStatus::Closed
        );
        assert_eq!(parent_record.closed_at_seq, Some(EventSeq::new(3)));

        let before_close = SessionId::new("before-close");
        let before_close_record = store
            .create_forked_session(CreateForkedSession {
                source_session_id: parent.clone(),
                session_id: before_close.clone(),
                source_seq: EventSeq::new(2),
                created_at_ms: 20,
            })
            .await
            .expect("fork before close");
        assert_eq!(
            before_close_record.lifecycle_status,
            SessionLifecycleStatus::Open
        );
        assert_eq!(before_close_record.closed_at_seq, None);

        let after_close = SessionId::new("after-close");
        let after_close_record = store
            .create_forked_session(CreateForkedSession {
                source_session_id: parent.clone(),
                session_id: after_close.clone(),
                source_seq: EventSeq::new(3),
                created_at_ms: 21,
            })
            .await
            .expect("fork after close");
        assert_eq!(
            after_close_record.lifecycle_status,
            SessionLifecycleStatus::Closed
        );
        assert_eq!(after_close_record.closed_at_seq, Some(EventSeq::new(3)));

        assert!(matches!(
            store.delete_closed_session(&parent).await,
            Err(SessionStoreError::SessionHasChildren { .. })
        ));
        store
            .delete_closed_session(&after_close)
            .await
            .expect("delete closed leaf");
        store
            .append(AppendSessionEvents {
                session_id: before_close.clone(),
                expected_head: before_close_record.head,
                events: vec![lifecycle_closed_event(22)],
            })
            .await
            .expect("close open fork");
        store
            .delete_closed_session(&before_close)
            .await
            .expect("delete second closed leaf");
        store
            .delete_closed_session(&parent)
            .await
            .expect("delete parent after fork leaves");
        assert!(
            store
                .load_session(&parent)
                .await
                .expect("load deleted parent")
                .is_none()
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn retention_roots_own_forks_and_delegated_children_but_not_clones() {
        let store = InMemorySessionStore::new();
        let root = SessionId::new("retention-root");
        store
            .create_session(CreateSession {
                metadata: Default::default(),
                session_id: root.clone(),
                display_name: None,
                display_name_source: None,
                origin: None,
                delete_after_close_ms: Some(100),
                created_at_ms: 1,
            })
            .await
            .expect("create retained root");
        let child = create_delegated(
            &store,
            "retention-child",
            subagent_origin(
                "retention-root",
                "retention-root",
                1,
                SubagentLimits::default(),
            ),
        )
        .await
        .expect("create delegated child");
        assert_eq!(child.retention_root_session_id, root);

        store
            .append(AppendSessionEvents {
                session_id: root.clone(),
                expected_head: None,
                events: vec![lifecycle_opened_event(10), lifecycle_closed_event(20)],
            })
            .await
            .expect("close root");

        let fork = store
            .create_forked_session(CreateForkedSession {
                source_session_id: root.clone(),
                session_id: SessionId::new("retention-fork"),
                source_seq: EventSeq::new(2),
                created_at_ms: 30,
            })
            .await
            .expect("fork root");
        assert_eq!(fork.retention_root_session_id, root);
        assert_eq!(fork.closed_at_ms, Some(20));
        assert_eq!(fork.delete_after_close_ms, None);

        assert!(matches!(
            store
                .set_session_retention(&child.session_id, Some(50))
                .await,
            Err(SessionStoreError::SessionRetentionOwnedBy {
                retention_root_session_id,
                ..
            }) if retention_root_session_id == root
        ));

        let clone = store
            .create_cloned_session(CreateClonedSession {
                source_session_id: root.clone(),
                session_id: SessionId::new("retention-clone"),
                created_at_ms: 40,
                opening_events: vec![lifecycle_opened_event(40), lifecycle_closed_event(41)],
            })
            .await
            .expect("clone root");
        assert_eq!(clone.retention_root_session_id, clone.session_id);
        assert_eq!(clone.delete_after_close_ms, None);

        assert!(
            store
                .list_retention_roots_due_for_deletion(119, None, 10)
                .await
                .expect("list before deadline")
                .is_empty()
        );
        assert_eq!(
            store
                .list_retention_roots_due_for_deletion(120, None, 10)
                .await
                .expect("list at deadline")
                .into_iter()
                .map(|record| record.session_id)
                .collect::<Vec<_>>(),
            vec![root.clone()]
        );
        assert!(matches!(
            store.delete_closed_session(&root).await,
            Err(SessionStoreError::SessionHasChildren { .. })
        ));
        assert!(matches!(
            store
                .delete_closed_sessions(DeleteClosedSessions {
                    session_id: root.clone(),
                    cascade: true,
                    due_at_or_before_ms: Some(120),
                })
                .await,
            Err(SessionStoreError::SessionTreeNotClosed { .. })
        ));

        close_session(&store, "retention-child").await;
        let deleted = store
            .delete_closed_sessions(DeleteClosedSessions {
                session_id: root.clone(),
                cascade: true,
                due_at_or_before_ms: Some(120),
            })
            .await
            .expect("delete retention tree");
        assert_eq!(deleted.deleted_session_ids.len(), 3);
        assert!(
            store
                .load_session(&root)
                .await
                .expect("load root")
                .is_none()
        );
        let surviving_clone = store
            .load_session(&clone.session_id)
            .await
            .expect("load clone")
            .expect("clone survives");
        assert_eq!(surviving_clone.source_session_id, None);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn controlled_projection_rejects_clones_and_forks() {
        let store = InMemorySessionStore::new();
        let parent = SessionId::new("controlled-parent");
        store
            .create_session(CreateSession {
                metadata: Default::default(),
                session_id: parent.clone(),
                display_name: None,
                display_name_source: None,
                origin: None,
                delete_after_close_ms: None,
                created_at_ms: 1,
            })
            .await
            .expect("create parent");
        store
            .append(AppendSessionEvents {
                session_id: parent.clone(),
                expected_head: None,
                events: vec![
                    lifecycle_opened_event(10),
                    declared_bindings_event(
                        11,
                        Some(crate::WorkflowEndpointRef {
                            workflow_id: "plugins/session-1".to_owned(),
                            workflow_kind: "PluginSessionWorkflow".to_owned(),
                        }),
                    ),
                ],
            })
            .await
            .expect("admit declaration");

        let parent_record = store
            .load_session(&parent)
            .await
            .expect("load parent")
            .expect("parent exists");
        assert!(parent_record.lifecycle_controlled);

        let clone_error = store
            .create_cloned_session(CreateClonedSession {
                source_session_id: parent.clone(),
                session_id: SessionId::new("controlled-clone"),
                created_at_ms: 20,
                opening_events: vec![lifecycle_opened_event(20)],
            })
            .await
            .expect_err("declared session cannot be cloned");
        assert!(matches!(
            clone_error,
            SessionStoreError::LifecycleControlledSessionCannotBranch { .. }
        ));

        let fork_error = store
            .create_forked_session(CreateForkedSession {
                source_session_id: parent.clone(),
                session_id: SessionId::new("controlled-fork"),
                source_seq: EventSeq::new(2),
                created_at_ms: 21,
            })
            .await
            .expect_err("declared session cannot be forked");
        assert!(matches!(
            fork_error,
            SessionStoreError::LifecycleControlledSessionCannotBranch { .. }
        ));

        let tool_only = SessionId::new("tool-only");
        store
            .create_session(CreateSession {
                metadata: Default::default(),
                session_id: tool_only.clone(),
                display_name: None,
                display_name_source: None,
                origin: None,
                delete_after_close_ms: None,
                created_at_ms: 30,
            })
            .await
            .expect("create tool-only session");
        store
            .append(AppendSessionEvents {
                session_id: tool_only.clone(),
                expected_head: None,
                events: vec![
                    lifecycle_opened_event(31),
                    declared_bindings_event(32, None),
                ],
            })
            .await
            .expect("admit tool-only bindings");
        let tool_only = store
            .load_session(&tool_only)
            .await
            .expect("load tool-only session")
            .expect("tool-only session exists");
        assert!(!tool_only.lifecycle_controlled);

        let tool_only_fork = store
            .create_forked_session(CreateForkedSession {
                source_session_id: tool_only.session_id,
                session_id: SessionId::new("tool-only-fork"),
                source_seq: EventSeq::new(2),
                created_at_ms: 33,
            })
            .await
            .expect("tool-only session remains forkable");
        assert!(!tool_only_fork.lifecycle_controlled);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn in_memory_session_store_rejects_expected_head_conflict() {
        let store = InMemorySessionStore::new();
        let session_id = SessionId::new("session-a");
        store
            .create_session(CreateSession {
                metadata: Default::default(),
                session_id: session_id.clone(),
                display_name: None,
                display_name_source: None,
                origin: None,
                delete_after_close_ms: None,
                created_at_ms: 1,
            })
            .await
            .expect("create session");
        let first = store
            .append(AppendSessionEvents {
                session_id: session_id.clone(),
                expected_head: None,
                events: vec![filler_event(10)],
            })
            .await
            .expect("append first");

        let error = store
            .append(AppendSessionEvents {
                session_id: session_id.clone(),
                expected_head: None,
                events: vec![filler_event(11)],
            })
            .await
            .expect_err("stale append fails");

        assert!(matches!(
            error,
            SessionStoreError::ExpectedHeadMismatch {
                expected: None,
                actual,
                ..
            } if actual.as_ref() == first.entries.last().map(|entry| &entry.position)
        ));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn in_memory_session_store_reports_typed_session_errors() {
        let store = InMemorySessionStore::new();
        let session_id = SessionId::new("session-a");
        store
            .create_session(CreateSession {
                metadata: Default::default(),
                session_id: session_id.clone(),
                display_name: None,
                display_name_source: None,
                origin: None,
                delete_after_close_ms: None,
                created_at_ms: 1,
            })
            .await
            .expect("create session");

        let duplicate = store
            .create_session(CreateSession {
                metadata: Default::default(),
                session_id: session_id.clone(),
                display_name: None,
                display_name_source: None,
                origin: None,
                delete_after_close_ms: None,
                created_at_ms: 2,
            })
            .await
            .expect_err("duplicate session fails");
        assert!(matches!(
            duplicate,
            SessionStoreError::SessionAlreadyExists { .. }
        ));

        let missing = store
            .append(AppendSessionEvents {
                session_id: SessionId::new("missing"),
                expected_head: None,
                events: vec![filler_event(10)],
            })
            .await
            .expect_err("missing session fails");
        assert!(matches!(missing, SessionStoreError::SessionNotFound { .. }));

        let conflict = store
            .append(AppendSessionEvents {
                session_id: session_id.clone(),
                expected_head: Some(SessionPosition {
                    seq: EventSeq::new(1),
                }),
                events: vec![filler_event(11)],
            })
            .await
            .expect_err("expected-head conflict fails");
        assert!(matches!(
            conflict,
            SessionStoreError::ExpectedHeadMismatch { .. }
        ));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn in_memory_session_store_clones_with_fresh_log_and_source_lineage() {
        let store = InMemorySessionStore::new();
        let source_id = SessionId::new("source");
        store
            .create_session(CreateSession {
                metadata: Default::default(),
                session_id: source_id.clone(),
                display_name: None,
                display_name_source: None,
                origin: None,
                delete_after_close_ms: None,
                created_at_ms: 1,
            })
            .await
            .expect("create source");
        store
            .append(AppendSessionEvents {
                session_id: source_id.clone(),
                expected_head: None,
                events: vec![filler_event(10), filler_event(11)],
            })
            .await
            .expect("append source");

        let child_id = SessionId::new("clone");
        let child = store
            .create_cloned_session(CreateClonedSession {
                source_session_id: source_id.clone(),
                session_id: child_id.clone(),
                created_at_ms: 20,
                opening_events: vec![filler_event(21)],
            })
            .await
            .expect("clone session");

        assert_eq!(child.source_session_id, Some(source_id));
        assert_eq!(child.source_seq, None);
        assert_eq!(
            child.head.as_ref().map(|head| head.seq),
            Some(EventSeq::new(1))
        );
        let page = store
            .read_after(ReadSessionEvents {
                session_id: child_id,
                after: None,
                limit: 10,
            })
            .await
            .expect("read clone");
        assert_eq!(page.entries.len(), 1);
        assert_eq!(page.entries[0].position.seq, EventSeq::new(1));
        assert_eq!(page.entries[0].observed_at_ms, 21);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn in_memory_fork_reads_stitch_multiple_levels_and_clamp_parent_tail() {
        let store = InMemorySessionStore::new();
        let root = SessionId::new("root");
        store
            .create_session(CreateSession {
                metadata: Default::default(),
                session_id: root.clone(),
                display_name: None,
                display_name_source: None,
                origin: None,
                delete_after_close_ms: None,
                created_at_ms: 1,
            })
            .await
            .expect("create root");
        store
            .append(AppendSessionEvents {
                session_id: root.clone(),
                expected_head: None,
                events: vec![filler_event(10), filler_event(11), filler_event(12)],
            })
            .await
            .expect("append root");

        let fork = SessionId::new("fork");
        store
            .create_forked_session(CreateForkedSession {
                source_session_id: root.clone(),
                session_id: fork.clone(),
                source_seq: EventSeq::new(2),
                created_at_ms: 20,
            })
            .await
            .expect("fork root");
        let fork_append = store
            .append(AppendSessionEvents {
                session_id: fork.clone(),
                expected_head: Some(SessionPosition {
                    seq: EventSeq::new(2),
                }),
                events: vec![filler_event(21), filler_event(22)],
            })
            .await
            .expect("append fork");
        assert_eq!(
            fork_append
                .entries
                .iter()
                .map(|entry| entry.position.seq)
                .collect::<Vec<_>>(),
            vec![EventSeq::new(3), EventSeq::new(4)]
        );

        store
            .append(AppendSessionEvents {
                session_id: root,
                expected_head: Some(SessionPosition {
                    seq: EventSeq::new(3),
                }),
                events: vec![filler_event(30)],
            })
            .await
            .expect("append root tail");

        let grandchild = SessionId::new("grandchild");
        store
            .create_forked_session(CreateForkedSession {
                source_session_id: fork.clone(),
                session_id: grandchild.clone(),
                source_seq: EventSeq::new(3),
                created_at_ms: 40,
            })
            .await
            .expect("fork fork");
        store
            .append(AppendSessionEvents {
                session_id: grandchild.clone(),
                expected_head: Some(SessionPosition {
                    seq: EventSeq::new(3),
                }),
                events: vec![filler_event(41)],
            })
            .await
            .expect("append grandchild");

        let page = store
            .read_after(ReadSessionEvents {
                session_id: grandchild,
                after: Some(EventSeq::new(1)),
                limit: 10,
            })
            .await
            .expect("read grandchild");
        assert_eq!(
            page.entries
                .iter()
                .map(|entry| (entry.position.seq.as_u64(), entry.observed_at_ms))
                .collect::<Vec<_>>(),
            vec![(2, 11), (3, 21), (4, 41)]
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn in_memory_safe_fork_seq_excludes_open_run_and_rejects_inside_run() {
        let store = InMemorySessionStore::new();
        let session_id = SessionId::new("session-a");
        store
            .create_session(CreateSession {
                metadata: Default::default(),
                session_id: session_id.clone(),
                display_name: None,
                display_name_source: None,
                origin: None,
                delete_after_close_ms: None,
                created_at_ms: 1,
            })
            .await
            .expect("create session");
        store
            .append(AppendSessionEvents {
                session_id: session_id.clone(),
                expected_head: None,
                events: vec![
                    filler_event(10),
                    run_event(11, event_kind::RUN_ACCEPTED),
                    run_event(12, event_kind::RUN_STARTED),
                ],
            })
            .await
            .expect("append open run");

        assert_eq!(
            store
                .safe_fork_seq(&session_id)
                .await
                .expect("safe fork seq"),
            EventSeq::new(1)
        );
        let error = store
            .create_forked_session(CreateForkedSession {
                source_session_id: session_id.clone(),
                session_id: SessionId::new("bad-fork"),
                source_seq: EventSeq::new(2),
                created_at_ms: 20,
            })
            .await
            .expect_err("fork inside open run fails");
        assert!(matches!(
            error,
            SessionStoreError::InvalidForkPoint {
                source_seq,
                ..
            } if source_seq == EventSeq::new(2)
        ));
    }
}
