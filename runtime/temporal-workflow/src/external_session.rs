//! Temporal boundary for an external session. Stream bytes and rendered input
//! stay inside activities. Workflow history holds CAS references and control facts.
use std::collections::BTreeMap;

use acp::{AcpCommand, AcpDriver, AcpFact, ConfigOption};
use harness::{
    EnvironmentId, RunSource, SessionId, SessionPosition,
    external::{ExternalConfigValue, ExternalSessionState},
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub const ACTIVITY_EXTERNAL_SESSION_OPEN: &str = "external_session_open";
pub const ACTIVITY_EXTERNAL_SESSION_TRANSPORT: &str = "external_session_transport";
pub const ACTIVITY_EXTERNAL_SESSION_PUMP: &str = "external_session_pump";
pub const ACTIVITY_EXTERNAL_SESSION_SEAL: &str = "external_session_seal";
pub const ACTIVITY_EXTERNAL_SESSION_POSITION: &str = "external_session_position";
pub const ACTIVITY_EXTERNAL_SESSION_SUBMISSION_MATCHES: &str =
    "external_session_submission_matches";
pub const ACTIVITY_EXTERNAL_SESSION_PREPARE_STEERING: &str = "external_session_prepare_steering";
pub const ACTIVITY_EXTERNAL_SESSION_PROMPT_NOTES: &str = "external_session_prompt_notes";
/// A pump failure the session store caused, such as a rejected commit. It
/// fails the controller instead of fencing the agent process.
pub const EXTERNAL_IMPORT_STORE_REJECTED_ERROR_TYPE: &str = "external_import_store_rejected";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExternalPromptNotesRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_identity: Option<harness::BlobRef>,
    pub environment_id: EnvironmentId,
    pub session_id: SessionId,
    pub after: u64,
    pub through: u64,
    pub command: AcpCommand,
    pub source: RunSource,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExternalPromptNotes {
    pub dispatch: Option<harness::external::ExternalAgentMessageDispatch>,
    pub entries: Vec<harness::ContextEntryInput>,
    /// Why the turn cannot start: a connected workspace was never complete on the
    /// machine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_ready: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExternalConfigOptions {
    pub options: Vec<ConfigOption>,
    pub overrides: BTreeMap<String, ExternalConfigValue>,
    pub revision: u64,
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
    pub options: BTreeMap<String, ExternalConfigValue>,
    pub display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name_source: Option<harness::storage::DisplayNameSource>,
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
            display_name_source: None,
            metadata: BTreeMap::new(),
            delete_after_close_ms: None,
            parent_session_id: None,
            continuation: None,
        }
    }
}

/// Open the session's log, or load an existing one for the same binding.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExternalOpenRequest {
    pub args: ExternalSessionArgs,
    pub observed_at_ms: u64,
}
/// The controller state folded from the whole log.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExternalOpenResult {
    pub state: ExternalSessionState,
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
}

/// What is worth knowing about a start that worked. Every other operation, and
/// a start with nothing to say, has none; so have the starts that were
/// recorded when the activity returned nothing.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalStartReport {
    /// Variables of the environment that the agent was started without.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing_variables: Vec<ExternalMissingVariable>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalMissingVariable {
    pub name: String,
    /// Why it is missing. Never holds a secret.
    pub reason: String,
}

impl ExternalStartReport {
    pub fn new<'a>(missing: impl IntoIterator<Item = (&'a str, &'a str)>) -> Self {
        Self {
            missing_variables: missing
                .into_iter()
                .map(|(name, reason)| ExternalMissingVariable {
                    name: name.to_owned(),
                    reason: reason.to_owned(),
                })
                .collect(),
        }
    }

    /// `the agent was started without JIRA_TOKEN: credential jira has expired`
    pub(crate) fn note(&self) -> Option<String> {
        (!self.missing_variables.is_empty()).then(|| {
            let missing = self
                .missing_variables
                .iter()
                .map(|variable| format!("{}: {}", variable.name, variable.reason))
                .collect::<Vec<_>>()
                .join("; ");
            format!("the agent was started without {missing}")
        })
    }
}

/// Import an instance's journal until a control frame, the instance's end,
/// preemption or the wait budget. Every page commits to the session store with
/// its transcript items and cursor before it is acknowledged.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExternalPumpRequest {
    pub session_id: SessionId,
    pub environment_id: EnvironmentId,
    pub instance_id: String,
    /// The run whose transcript the agent's content belongs to. Without one,
    /// content is not imported.
    pub run_id: Option<u64>,
    pub cursor: u64,
    pub expected_head: Option<SessionPosition>,
    /// Protocol state at `cursor`, without its configuration catalog. A drain
    /// of a stopped instance has none and interprets no control frames.
    pub driver: Option<AcpDriver>,
    /// The drained instance was restoring its conversation, so its remaining
    /// frames replay retained history and are not imported.
    pub replaying: bool,
    pub wait_ms: u64,
    pub observed_at_ms: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExternalPumpResult {
    /// Journal position committed through, and the session head after it.
    pub cursor: u64,
    pub head: Option<SessionPosition>,
    pub stop: ExternalPumpStop,
}

/// Why a pump returned before its budget. Empty when it was preempted or its
/// budget ran out.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalPumpStop {
    /// The driver transition of the control frame committed last.
    pub control: Option<ExternalControl>,
    /// Why the instance can no longer be driven.
    pub lost: Option<String>,
    /// The instance ended and its journal was read to its end.
    pub settled: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalControl {
    pub driver: AcpDriver,
    pub facts: Vec<AcpFact>,
    pub commands: Vec<AcpCommand>,
}

/// Where the import of an instance stands, for a controller whose pump ended
/// without a result. A stop the controller has not seen is returned with it.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExternalPositionRequest {
    pub session_id: SessionId,
    pub instance_id: String,
    pub cursor: u64,
}

/// Commit the run's open transcript items. Store only: it works while the
/// environment is unreachable.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExternalSealRequest {
    pub session_id: SessionId,
    pub instance_id: String,
    pub run_id: u64,
    pub expected_head: Option<SessionPosition>,
    pub observed_at_ms: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExternalSealResult {
    pub head: Option<SessionPosition>,
    pub output: Option<harness::BlobRef>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub steering_target: Option<harness::RunId>,
    pub session_id: SessionId,
    pub submission_id: harness::SubmissionId,
    pub source: RunSource,
    pub notify: Vec<harness::RunTerminalNotifyIntent>,
}
