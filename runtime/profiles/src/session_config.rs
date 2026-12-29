//! What somebody chose for a session, as the database holds it.

use api::{AgentConfig, AgentProfile, ModelConfig, ProfileId, SessionEnvironment, SessionProfile};
use async_trait::async_trait;
use harness::{
    SubmissionId,
    session::SessionId,
    storage::{CreateSession, SessionEngine, SessionRecord, SessionStoreError},
};
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// A profile, or a configuration of the session's own.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SessionSource {
    Profile {
        profile_id: ProfileId,
        /// Absent while the session follows the latest revision.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        revision: Option<u64>,
    },
    Config {
        config: Box<AgentConfig>,
    },
}

impl SessionSource {
    /// `read` is what `ProfileStore::read_session_profile` returned for `profile`. If the
    /// session doesn't follow, it stays on that revision.
    pub fn profile(profile: &SessionProfile, read: &AgentProfile) -> Self {
        Self::Profile {
            profile_id: read.profile_id.clone(),
            revision: (!profile.follow).then_some(read.revision),
        }
    }

    pub fn config(config: AgentConfig) -> Self {
        Self::Config {
            config: Box::new(config),
        }
    }

    /// The profile as the API shows it.
    pub fn session_profile(&self) -> Option<SessionProfile> {
        match self {
            Self::Profile {
                profile_id,
                revision,
            } => Some(SessionProfile {
                profile_id: profile_id.clone(),
                revision: *revision,
                follow: revision.is_none(),
            }),
            Self::Config { .. } => None,
        }
    }
}

/// The row of a session that is about to start. It is written together with the session's own
/// and gets revision 1.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewSessionConfig {
    pub source: SessionSource,
    /// What the session chose itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment: Option<SessionEnvironment>,
    /// The model of the profile or configuration, else the universe's default now. It never
    /// changes. A configuration without a model uses it, and its provider and API kind hold for
    /// the whole session.
    pub model: ModelConfig,
}

/// What somebody chose for a session of Lightspeed's own agent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionConfigRecord {
    pub source: SessionSource,
    /// What the session chose itself. Without effect while its configuration has no
    /// `environmentUse`.
    pub environment: Option<SessionEnvironment>,
    /// The model that the session started with, for `resolve_config`.
    pub model: ModelConfig,
    /// Goes up with every change of the source or the environment.
    pub revision: u64,
    pub updated_at_ms: i64,
}

/// What the active configuration of a session should be made from. Equal numbers mean an equal
/// configuration, because no revision ever changes. For a profile that was deleted, it is the
/// last revision.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WantedRevisions {
    pub config_revision: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_id: Option<ProfileId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_revision: Option<u64>,
}

/// Open sessions that take every new revision of a profile.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProfileFollowers {
    pub sessions: u64,
    /// Those that chose no machine themselves, so that they move if the profile names another.
    pub on_profile_machine: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum SessionConfigError {
    /// There is no such session, or it has no configuration because an external agent runs it.
    #[error("session {session_id} has no config")]
    NotFound { session_id: SessionId },

    #[error("session {session_id} is closed")]
    Closed { session_id: SessionId },

    #[error("config revision conflict for session {session_id}: expected {expected}, got {actual}")]
    RevisionConflict {
        session_id: SessionId,
        expected: u64,
        actual: u64,
    },

    #[error("session config store failure: {message}")]
    Store { message: String },
}

/// Callers check a configuration before they save it: with `resolve_config`, and that what it
/// names exists.
#[async_trait]
pub trait SessionConfigStore: Send + Sync {
    /// `SessionStore::create_session_with_engine`, with the row of the configuration in the same
    /// transaction. `None` is for external agents.
    async fn create_session_with_config(
        &self,
        session: CreateSession,
        engine: SessionEngine,
        config: Option<NewSessionConfig>,
    ) -> Result<SessionRecord, SessionStoreError>;

    /// `SessionStore::reserve_subagent_assignment`, with the row of the configuration if this
    /// creates the child. An existing child keeps its own.
    async fn reserve_subagent_assignment_with_config(
        &self,
        execution_id: &str,
        submission_id: &SubmissionId,
        child: CreateSession,
        engine: SessionEngine,
        existing: bool,
        config: Option<NewSessionConfig>,
    ) -> Result<SessionRecord, SessionStoreError>;

    /// `None` if the session does not exist or has no configuration.
    async fn read_session_config(
        &self,
        session_id: &SessionId,
    ) -> Result<Option<SessionConfigRecord>, SessionConfigError>;

    /// Replace the profile or configuration, and with `environment` also what the session chose
    /// itself. Without a change, the revision stays.
    async fn put_session_source(
        &self,
        session_id: &SessionId,
        source: SessionSource,
        environment: Option<Option<SessionEnvironment>>,
        expected_revision: Option<u64>,
        now_ms: i64,
    ) -> Result<SessionConfigRecord, SessionConfigError>;

    /// Replace what the session chose itself; `None` removes it. Without a change, the
    /// revision stays.
    async fn put_session_environment(
        &self,
        session_id: &SessionId,
        environment: Option<SessionEnvironment>,
        expected_revision: Option<u64>,
        now_ms: i64,
    ) -> Result<SessionConfigRecord, SessionConfigError>;

    /// The check before each run. It loads no document.
    async fn wanted_revisions(
        &self,
        session_id: &SessionId,
    ) -> Result<Option<WantedRevisions>, SessionConfigError>;

    async fn count_followers(
        &self,
        profile_id: &ProfileId,
    ) -> Result<ProfileFollowers, SessionConfigError>;
}
