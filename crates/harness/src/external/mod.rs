//! Durable observations from an environment-hosted harness. Drivers interpret
//! the native batches when projecting a transcript. Only control facts drive
//! the deterministic session controller.
pub mod acp;

use crate::session::UncommittedStoredEvent;
use crate::{
    Attribution, BlobRef, CodecError, ContextEntryInput, ContextEntryKey, RunSource,
    RunTerminalNotifyIntent, StoredEvent, SubmissionId,
};
use serde::{Deserialize, Serialize};

pub mod kind {
    pub const PREFIX: &str = "lightspeed.external.";
    pub const CONFIG_CHANGED: &str = "lightspeed.external.session.config_changed";
    pub const OPENED: &str = "lightspeed.external.session.opened";
    pub const AGENT_MESSAGE_ACCEPTED: &str = "lightspeed.external.agent_message.accepted";
    pub const CLOSED: &str = "lightspeed.external.session.closed";
    pub const INSTANCE_STARTED: &str = "lightspeed.external.instance.started";
    pub const INSTANCE_STOPPED: &str = "lightspeed.external.instance.stopped";
    pub const INSTANCE_LOST: &str = "lightspeed.external.instance.lost";
    pub const CAPABILITIES_NEGOTIATED: &str =
        "lightspeed.external.instance.capabilities_negotiated";
    pub const CONVERSATION_BOUND: &str = "lightspeed.external.conversation.bound";
    pub const RUN_ACCEPTED: &str = "lightspeed.external.run.accepted";
    pub const STEERING_ACCEPTED: &str = "lightspeed.external.run.steering_accepted";
    pub const RUN_STARTED: &str = "lightspeed.external.run.started";
    pub const CANCELLATION_REQUESTED: &str = "lightspeed.external.run.cancellation_requested";
    pub const RUN_COMPLETED: &str = "lightspeed.external.run.completed";
    pub const RUN_CANCELLED: &str = "lightspeed.external.run.cancelled";
    pub const RUN_FAILED: &str = "lightspeed.external.run.failed";
    pub const RUN_INTERRUPTED: &str = "lightspeed.external.run.interrupted";
    pub const COMMAND_DISPATCHED: &str = "lightspeed.external.command.dispatched";
    pub const INTERACTION_REQUESTED: &str = "lightspeed.external.interaction.requested";
    pub const INTERACTION_DECIDED: &str = "lightspeed.external.interaction.decided";
    pub const INTERACTION_EXPIRED: &str = "lightspeed.external.interaction.expired";
    pub const UPDATES_IMPORTED: &str = "lightspeed.external.updates.imported";
    pub const GAP: &str = "lightspeed.external.updates.gap";
    pub const TRANSCRIPT_ITEM_COMMITTED: &str = "lightspeed.external.transcript.item_committed";
    pub const ALL: &[&str] = &[
        OPENED,
        CONFIG_CHANGED,
        AGENT_MESSAGE_ACCEPTED,
        STEERING_ACCEPTED,
        CLOSED,
        INSTANCE_STARTED,
        INSTANCE_STOPPED,
        INSTANCE_LOST,
        CAPABILITIES_NEGOTIATED,
        CONVERSATION_BOUND,
        RUN_ACCEPTED,
        RUN_STARTED,
        CANCELLATION_REQUESTED,
        RUN_COMPLETED,
        RUN_CANCELLED,
        RUN_FAILED,
        RUN_INTERRUPTED,
        COMMAND_DISPATCHED,
        INTERACTION_REQUESTED,
        INTERACTION_DECIDED,
        INTERACTION_EXPIRED,
        UPDATES_IMPORTED,
        GAP,
        TRANSCRIPT_ITEM_COMMITTED,
    ];
    pub const RUN_RECORD_KINDS: &[&str] = &[
        RUN_ACCEPTED,
        RUN_STARTED,
        CANCELLATION_REQUESTED,
        RUN_COMPLETED,
        RUN_CANCELLED,
        RUN_FAILED,
        RUN_INTERRUPTED,
        INTERACTION_REQUESTED,
        INTERACTION_DECIDED,
        INTERACTION_EXPIRED,
    ];
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExternalInteractionOption {
    pub option_id: String,
    pub name: String,
    pub kind: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ExternalItemKind {
    Assistant,
    Reasoning,
    ToolCall,
    ToolResult,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalTranscriptItem {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    pub item_id: String,
    pub kind: ExternalItemKind,
    pub text_ref: Option<BlobRef>,
    pub native_ref: Option<BlobRef>,
    pub native_id: Option<String>,
    pub title: Option<String>,
    pub status: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalAgentMessageDispatch {
    /// Notes through this log sequence were included or explicitly rejected by this dispatch.
    pub through: u64,
    pub undeliverable: Vec<u64>,
    pub deferred: bool,
    pub max_message_bytes: u64,
}

impl ExternalAgentMessageDispatch {
    pub fn warning(&self) -> Option<String> {
        let mut issues = Vec::new();
        if !self.undeliverable.is_empty() {
            let sequences = self
                .undeliverable
                .iter()
                .map(u64::to_string)
                .collect::<Vec<_>>()
                .join(", ");
            issues.push(format!(
                "Could not deliver agent messages from session events {sequences}. Each exceeds the {}-byte ACP prompt limit.",
                self.max_message_bytes,
            ));
        }
        if self.deferred {
            issues.push(
                "Additional agent messages remain queued for a later explicit prompt.".into(),
            );
        }
        (!issues.is_empty()).then(|| issues.join(" "))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum ExternalEvent {
    /// A passive note durably accepted for inclusion at a future prompt boundary.
    #[serde(rename = "lightspeed.external.agent_message.accepted")]
    AgentMessageAccepted {
        key: ContextEntryKey,
        entry: ContextEntryInput,
    },
    #[serde(rename = "lightspeed.external.transcript.item_committed")]
    TranscriptItemCommitted {
        run_id: u64,
        instance_id: String,
        item: ExternalTranscriptItem,
    },
    #[serde(rename = "lightspeed.external.session.opened")]
    Opened {
        environment_id: String,
        agent_id: String,
        driver: String,
        cwd: Option<String>,
    },
    /// The full set of explicit overrides. The launch document can establish
    /// revision one before a conversation exists. Later edits record accepted values.
    #[serde(rename = "lightspeed.external.session.config_changed")]
    ConfigChanged {
        revision: u64,
        options: std::collections::BTreeMap<String, acp::ConfigValue>,
    },
    #[serde(rename = "lightspeed.external.session.closed")]
    Closed {},
    #[serde(rename = "lightspeed.external.instance.started")]
    InstanceStarted { instance_id: String },
    #[serde(rename = "lightspeed.external.instance.stopped")]
    InstanceStopped { instance_id: String },
    #[serde(rename = "lightspeed.external.instance.lost")]
    InstanceLost { instance_id: String, reason: String },
    #[serde(rename = "lightspeed.external.instance.capabilities_negotiated")]
    CapabilitiesNegotiated {
        instance_id: String,
        load_session: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        supports_steering: bool,
    },
    #[serde(rename = "lightspeed.external.conversation.bound")]
    ConversationBound {
        instance_id: String,
        conversation_id: String,
        restored: bool,
    },
    #[serde(rename = "lightspeed.external.run.accepted")]
    RunAccepted {
        run_id: u64,
        submission_id: Option<SubmissionId>,
        source: RunSource,
        requested_by: Option<Attribution>,
        notify_on_terminal: Vec<RunTerminalNotifyIntent>,
    },
    /// Recorded only after the agent confirms injection into the active prompt.
    #[serde(rename = "lightspeed.external.run.steering_accepted")]
    SteeringAccepted {
        run_id: u64,
        submission_id: SubmissionId,
        input: Vec<ContextEntryInput>,
        requested_by: Option<Attribution>,
    },
    #[serde(rename = "lightspeed.external.run.started")]
    RunStarted { run_id: u64 },
    #[serde(rename = "lightspeed.external.run.cancellation_requested")]
    CancellationRequested {
        run_id: u64,
        requested_by: Option<Attribution>,
    },
    #[serde(rename = "lightspeed.external.run.completed")]
    RunCompleted {
        run_id: u64,
        output_ref: Option<BlobRef>,
        stop_reason: String,
    },
    #[serde(rename = "lightspeed.external.run.cancelled")]
    RunCancelled { run_id: u64 },
    #[serde(rename = "lightspeed.external.run.failed")]
    RunFailed { run_id: u64, reason: String },
    #[serde(rename = "lightspeed.external.run.interrupted")]
    RunInterrupted { run_id: u64, reason: String },
    #[serde(rename = "lightspeed.external.command.dispatched")]
    CommandDispatched {
        run_id: Option<u64>,
        instance_id: String,
        operation_id: String,
        /// Notes considered when preparing this prompt.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent_messages: Option<ExternalAgentMessageDispatch>,
    },
    #[serde(rename = "lightspeed.external.interaction.requested")]
    InteractionRequested {
        run_id: u64,
        interaction_id: String,
        subject: String,
        options: Vec<ExternalInteractionOption>,
    },
    #[serde(rename = "lightspeed.external.interaction.decided")]
    InteractionDecided {
        run_id: u64,
        interaction_id: String,
        option_id: Option<String>,
        decision: crate::ApprovalDecision,
        note: Option<String>,
        decided_by: Option<Attribution>,
    },
    #[serde(rename = "lightspeed.external.interaction.expired")]
    InteractionExpired { run_id: u64, interaction_id: String },
    #[serde(rename = "lightspeed.external.updates.imported")]
    UpdatesImported {
        run_id: Option<u64>,
        instance_id: String,
        from: u64,
        through: u64,
        batch_ref: BlobRef,
        /// Identifies the native wire format and version (for example, `acp-v1`).
        driver: String,
        replay: bool,
    },
    #[serde(rename = "lightspeed.external.updates.gap")]
    Gap {
        run_id: Option<u64>,
        instance_id: String,
        from: u64,
        through: u64,
    },
}
impl ExternalEvent {
    pub fn run_id(&self) -> Option<u64> {
        match self {
            Self::TranscriptItemCommitted { run_id, .. }
            | Self::RunAccepted { run_id, .. }
            | Self::SteeringAccepted { run_id, .. }
            | Self::RunStarted { run_id, .. }
            | Self::CancellationRequested { run_id, .. }
            | Self::RunCompleted { run_id, .. }
            | Self::RunCancelled { run_id, .. }
            | Self::RunFailed { run_id, .. }
            | Self::RunInterrupted { run_id, .. }
            | Self::InteractionRequested { run_id, .. }
            | Self::InteractionDecided { run_id, .. }
            | Self::InteractionExpired { run_id, .. } => Some(*run_id),
            Self::CommandDispatched { run_id, .. }
            | Self::UpdatesImported { run_id, .. }
            | Self::Gap { run_id, .. } => *run_id,

            _ => None,
        }
    }
    pub fn uncommitted(&self, observed_at_ms: u64) -> Result<UncommittedStoredEvent, CodecError> {
        let mut joins = std::collections::BTreeMap::new();
        if let Some(run_id) = self.run_id() {
            joins.insert("run_id".to_owned(), run_id.to_string());
        }
        Ok(UncommittedStoredEvent {
            observed_at_ms,
            joins,
            event: ExternalCodec.encode_event(self)?,
        })
    }

    fn validate(&self) -> Result<(), CodecError> {
        if self
            .run_id()
            .is_some_and(|id| id == 0 || id > i64::MAX as u64)
        {
            return Err(CodecError::Failed {
                message: "external run ID must fit a positive stored run ID".into(),
            });
        }
        if let Self::UpdatesImported { from, through, .. } | Self::Gap { from, through, .. } = self
            && (*from == 0 || from > through)
        {
            return Err(CodecError::Failed {
                message: "invalid inclusive external journal range".into(),
            });
        }
        Ok(())
    }
}

pub struct ExternalCodec;

impl ExternalCodec {
    pub fn encode_event(&self, event: &ExternalEvent) -> Result<StoredEvent, CodecError> {
        event.validate()?;
        let value = serde_json::to_value(event).map_err(codec_error)?;
        let serde_json::Value::Object(tagged) = value else {
            return Err(CodecError::Failed {
                message: "expected tagged external event".into(),
            });
        };
        let (kind, payload) = tagged
            .into_iter()
            .next()
            .ok_or_else(|| CodecError::Failed {
                message: "empty external event".into(),
            })?;
        Ok(StoredEvent::new(kind, 1, payload))
    }

    pub fn decode_event(&self, event: &StoredEvent) -> Result<ExternalEvent, CodecError> {
        if event.version != 1 || !kind::ALL.contains(&event.kind.as_str()) {
            return Err(CodecError::Unsupported {
                kind: event.kind.clone(),
                version: event.version,
            });
        }
        let value = serde_json::json!({(event.kind.clone()):event.payload.clone()});
        let decoded: ExternalEvent = serde_json::from_value(value).map_err(codec_error)?;
        decoded.validate()?;
        Ok(decoded)
    }
}
fn codec_error(error: serde_json::Error) -> CodecError {
    CodecError::Failed {
        message: error.to_string(),
    }
}

#[cfg(test)]
mod tests;
