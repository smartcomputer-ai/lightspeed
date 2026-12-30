mod activity_payload;
pub mod bots;
mod cancellation;
mod code_execution;
mod emission_signal;
pub(crate) mod external;
pub use external::ExternalSessionWorkflow;
mod agent_assignment;
mod session;
mod transcriptions;

pub(crate) use activity_payload::fail_task_if_undecodable;
pub(crate) use cancellation::{WorkflowContextExt, signal_options};
pub use emission_signal::emission_signal_input;
pub(crate) use emission_signal::receive_emission;

pub use agent_assignment::{
    SUBAGENT_SESSION_ID_PREFIX, SubagentExecutionWorkflow, subagent_child_session_id,
    subagent_submission_id,
};
pub use bots::{BotControllerWorkflow, BotTriggerFireWorkflow};
pub use code_execution::CodeExecutionWorkflow;
pub use session::{AgentSessionWorkflow, run_terminal_emissions};

pub use transcriptions::{
    TranscriptionActivityResult, TranscriptionSnapshot, TranscriptionWorkflow,
    TranscriptionWorkflowArgs, transcription_id, transcription_workflow_id,
};
