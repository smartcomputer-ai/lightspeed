//! Temporal boundary for an external session. Stream bytes and rendered input
//! stay inside activities. Workflow history holds CAS references and control facts.
use std::collections::BTreeMap;

use harness::{
    EnvironmentId, RunSource, SessionId, SessionPosition,
    external::{
        ExternalEvent,
        acp::{AcpCommand, AcpDriver, AcpFact, ConfigOption, ConfigValue},
    },
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub const ACTIVITY_EXTERNAL_SESSION_OPEN: &str = "external_session_open";
pub const ACTIVITY_EXTERNAL_SESSION_TRANSPORT: &str = "external_session_transport";
pub const ACTIVITY_EXTERNAL_SESSION_COMMIT: &str = "external_session_commit";
pub const ACTIVITY_EXTERNAL_SESSION_IMPORT: &str = "external_session_import";
pub const ACTIVITY_EXTERNAL_SESSION_SUBMISSION_MATCHES: &str =
    "external_session_submission_matches";
pub const ACTIVITY_EXTERNAL_SESSION_PREPARE_STEERING: &str = "external_session_prepare_steering";
pub const ACTIVITY_EXTERNAL_SESSION_PROMPT_NOTES: &str = "external_session_prompt_notes";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExternalPromptNotesRequest {
    pub environment_id: EnvironmentId,
    pub session_id: SessionId,
    pub after: u64,
    pub through: u64,
    pub command: AcpCommand,
    pub source: RunSource,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExternalPromptNotes {
    pub dispatch: harness::external::ExternalAgentMessageDispatch,
    pub entries: Vec<harness::ContextEntryInput>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExternalConfigOptions {
    pub options: Vec<ConfigOption>,
    pub overrides: BTreeMap<String, ConfigValue>,
    pub revision: u64,
    #[serde(default)]
    pub requires_confirmation: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExternalSessionArgs {
    pub universe_id: Uuid,
    pub session_id: SessionId,
    pub environment_id: EnvironmentId,
    pub agent_id: String,
    pub working_directory: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub options: BTreeMap<String, ConfigValue>,
    pub display_name: Option<String>,
    pub metadata: BTreeMap<String, String>,
    pub delete_after_close_ms: Option<u64>,
    /// Delegated workflows append to a reserved child. A discarded reservation
    /// must never be recreated as an independent root session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_session_id: Option<SessionId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) continuation: Option<Box<crate::workflows::external::Snapshot>>,
}
impl ExternalSessionArgs {
    pub fn new(
        universe_id: Uuid,
        session_id: SessionId,
        environment_id: EnvironmentId,
        agent_id: String,
        working_directory: Option<String>,
    ) -> Self {
        Self {
            universe_id,
            session_id,
            environment_id,
            agent_id,
            working_directory,
            options: BTreeMap::new(),
            display_name: None,
            metadata: BTreeMap::new(),
            delete_after_close_ms: None,
            parent_session_id: None,
            continuation: None,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExternalOpenRequest {
    pub args: ExternalSessionArgs,
    pub observed_at_ms: u64,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExternalOpenResult {
    pub head: SessionPosition,
    pub cwd: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExternalTransportRequest {
    pub environment_id: EnvironmentId,
    pub instance_id: String,
    pub operation: ExternalTransportOperation,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum ExternalTransportOperation {
    Start {
        agent_id: String,
        cwd: String,
    },
    Send {
        command: AcpCommand,
        prompt: Option<RunSource>,
    },
    Stop,
    Ack {
        through: u64,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExternalImportRequest {
    pub wait_ms: u64,
    /// A stopping generation can still have output in its pipe. If a restore
    /// was in progress, that tail belongs to retained conversation history.
    pub drain_replay: Option<bool>,
    pub environment_id: EnvironmentId,
    pub instance_id: String,
    pub cursor: u64,
    pub driver: AcpDriver,
    pub run_id: Option<u64>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExternalImportResult {
    /// Present for reads whose semantic content is committed separately before acknowledgment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub semantic_replay: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visible_through: Option<u64>,
    pub settled: bool,
    pub driver: AcpDriver,
    pub cursor: u64,
    pub events: Vec<ExternalEvent>,
    pub commands: Vec<AcpCommand>,
    pub facts: Vec<AcpFact>,
    pub lost: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExternalSteeringRequest {
    pub session_id: SessionId,
    pub environment_id: EnvironmentId,
    pub run_id: harness::RunId,
    pub submission_id: harness::SubmissionId,
    pub command: AcpCommand,
    pub input: Vec<harness::ContextEntryInput>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum ExternalSteeringPreparation {
    Ready,
    AlreadyDelivered,
    Rejected(api::AgentApiError),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExternalSubmissionRequest {
    pub session_id: SessionId,
    pub submission_id: harness::SubmissionId,
    pub source: RunSource,
    pub notify: Vec<harness::RunTerminalNotifyIntent>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExternalCommitRequest {
    pub session_id: SessionId,
    pub environment_id: EnvironmentId,
    pub instance_id: String,
    pub run_id: Option<u64>,
    pub from: u64,
    pub through: u64,
    pub replay: bool,
    pub finalized: bool,
    /// The interval ends at an acknowledgement of input injected into the run.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub steering_accepted: bool,
    pub visible_through: Option<u64>,
    pub expected_head: Option<SessionPosition>,
    pub observed_at_ms: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExternalCommitResult {
    pub head: Option<SessionPosition>,
    pub output: Option<harness::BlobRef>,
}
