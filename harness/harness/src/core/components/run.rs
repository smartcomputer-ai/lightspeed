use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::core::components::context::{EntryGuard, entry_guard};
use crate::core::components::running_command;
use crate::{
    ActiveToolBatch, AwaitOutcome, BlobRef, CompletedToolBatch, ContextEntryId, ContextEntryInput,
    CoreAgentEvent, CoreAgentEventProposal, CoreAgentJoins, CoreAgentState, CoreAgentStatus,
    DomainError, EventSeq, InteractionId, InteractionRecord, InteractionStatus, LlmFinish,
    LlmUsage, PlanningError, PromiseId, RunConfig, RunId, RunModelFacts, SteeringId, SubmissionId,
    ToolBatchId, ToolCallId, TurnId, TurnOutcome, TurnState, TurnStatus,
};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
// Accepted run payloads intentionally keep their durable event shape inline.
#[allow(clippy::large_enum_variant)]
pub enum Event {
    Accepted(AcceptedRunEvent),
    Started {
        run_id: RunId,
    },
    /// What the run needs was looked up after it started. Changed tools, context and
    /// configuration stand before this event in the same append.
    Prepared {
        run_id: RunId,
        /// The input of a run that started from a detached result, which only had a
        /// reference to it. Empty for a run that was accepted with its input.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        input: Vec<ContextEntryInput>,
        model_facts: RunModelFacts,
    },
    SteeringAccepted {
        run_id: RunId,
        steering_id: SteeringId,
        submission_id: SubmissionId,
        input: Vec<ContextEntryInput>,
        /// Who asked, as the API boundary attributed the request.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        requested_by: Option<crate::Attribution>,
    },
    CancellationRequested {
        run_id: RunId,
        /// Who asked, as the API boundary attributed the request.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        requested_by: Option<crate::Attribution>,
    },
    /// The run has its answer while these commands of it still run, and the model is
    /// asked about them once. See [`crate::RunningCommandsQuestion`].
    RunningCommandsRaised {
        run_id: RunId,
        promise_ids: Vec<PromiseId>,
    },
    Completed {
        run_id: RunId,
        output: Option<crate::ContentRef>,
    },
    Failed {
        run_id: RunId,
        failure: RunFailure,
    },
    Cancelled {
        run_id: RunId,
    },
    /// Forced terminal transition for a wedged run: unlike `Cancelled`, this
    /// applies from any non-terminal status and does not require open turns
    /// or tool batches to be drained first. Emitted by watchdog/force-close
    /// recovery paths, never by normal planning. The watchdog's admission answers
    /// open tool calls in the same append, because the session lives on.
    ForceCancelled {
        run_id: RunId,
    },
    /// A queued run removed without ever starting (force-close drains the
    /// queue). Recorded as a `Cancelled` run record.
    QueuedCancelled {
        run_id: RunId,
        /// Who cancelled it; absent when force-close drained the queue.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        requested_by: Option<crate::Attribution>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcceptedRun {
    pub run_id: RunId,
    pub submission_id: Option<SubmissionId>,
    pub source: RunSource,
    pub run_config: RunConfig,
    /// As on [`AcceptedRunEvent`].
    #[serde(flatten)]
    pub model_facts: RunModelFacts,
    /// As on [`AcceptedRunEvent`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub prepare_at_start: bool,
    pub config_revision: u64,
    /// Durable event-log position and wall-clock time of acceptance. These
    /// metadata facts let current-state readers page runs without replaying
    /// their event ranges.
    pub first_seq: EventSeq,
    pub accepted_at_ms: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notify_on_terminal: Vec<RunTerminalNotifyIntent>,
}

impl AcceptedRun {
    pub fn steerable_input(&self) -> Option<&[ContextEntryInput]> {
        self.source
            .steerable_input(self.submission_id.as_ref(), &self.notify_on_terminal)
    }
}

impl RunSource {
    /// Only caller messages can change delivery mode. Internal deliveries
    /// retain their own lifecycle, receipt and terminal notification.
    pub fn steerable_input(
        &self,
        submission_id: Option<&SubmissionId>,
        notify: &[RunTerminalNotifyIntent],
    ) -> Option<&[ContextEntryInput]> {
        let RunSource::Input { input } = self else {
            return None;
        };
        if !notify.is_empty()
            || submission_id.is_some_and(|id| {
                [
                    "internal:",
                    "detached_promise_",
                    "answer-interaction_",
                    crate::SUBAGENT_SUBMISSION_PREFIX,
                    "bot-event-v1-",
                ]
                .iter()
                .any(|prefix| id.as_str().starts_with(*prefix))
            })
            || input.is_empty()
            || !input.iter().all(|entry| {
                matches!(
                    entry.kind,
                    crate::ContextEntryKind::Message {
                        role: crate::ContextMessageRole::User,
                    }
                )
            })
        {
            return None;
        }
        Some(input)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SteeringBatch {
    pub steering_id: SteeringId,
    pub submission_id: SubmissionId,
    pub input: Vec<ContextEntryInput>,
    pub entry_ids: Vec<ContextEntryId>,
    /// The first turn whose planned request carried this batch. A planned request
    /// says nothing about what the provider did with it; `delivered` does.
    pub consumed_by_turn_id: Option<TurnId>,
    /// A provider accepted a request that carried this batch, as
    /// [`TurnOutcome::delivers_carried_input`] defines it. A batch first carried by
    /// a request the provider rejected was never delivered and leaves the context
    /// before its run ends.
    #[serde(default = "delivered_before_it_was_recorded")]
    pub delivered: bool,
}

/// State written before delivery was recorded cannot say whether a model answered
/// its input. It reads as delivered, so a run in flight across that change keeps its
/// input, as the build that wrote the state would have.
fn delivered_before_it_was_recorded() -> bool {
    true
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveRun {
    #[serde(default)]
    pub context_recovery: ContextRecoveryState,
    pub run_id: RunId,
    pub status: RunStatus,
    pub submission_id: Option<SubmissionId>,
    pub source: RunSource,
    pub input_entry_ids: Vec<ContextEntryId>,
    /// The first turn whose planned request carried the run's input. A planned
    /// request says nothing about what the provider did with it; `input_delivered`
    /// does.
    pub input_consumed_by_turn_id: Option<TurnId>,
    /// A provider accepted a request that carried the run's input, as
    /// [`TurnOutcome::delivers_carried_input`] defines it. Kept here and not read
    /// off `turns`, which loses settled records.
    #[serde(default = "delivered_before_it_was_recorded")]
    pub input_delivered: bool,
    pub run_config: RunConfig,
    /// What is known about the run's model, from [`Event::Prepared`]. A run that was
    /// ready when it was accepted has it from [`AcceptedRunEvent`].
    #[serde(flatten)]
    pub model_facts: RunModelFacts,
    /// The run has started and waits for [`Event::Prepared`]. No turn starts before.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub awaiting_preparation: bool,
    /// The configuration the run was prepared with. Until then, the one it was
    /// accepted with.
    pub config_revision: u64,
    pub first_seq: EventSeq,
    pub accepted_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at_ms: Option<u64>,
    /// Provider usage accumulated as generation-completed events apply.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<LlmUsage>,
    pub steering: Vec<SteeringBatch>,
    pub turns: BTreeMap<TurnId, TurnState>,
    /// Turns this run has started. Counted apart from `turns`, which may lose
    /// settled records, because a turn limit has to see every one of them.
    #[serde(default)]
    pub turn_count: u32,
    /// This run has made its one compaction attempt at the structural entry limit,
    /// and has not been back under that limit since.
    #[serde(default)]
    pub entry_guard_attempted: bool,
    pub active_turn_id: Option<TurnId>,
    pub active_tool_batch_id: Option<ToolBatchId>,
    /// Single-use blocking interactions owned by this run. A settled one leaves
    /// materialized state at the next turn or batch boundary, and the rest with the
    /// active run; their immutable audit trail remains in the session event log.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub interactions: BTreeMap<InteractionId, InteractionRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parked_tool_batch: Option<ParkedToolBatch>,
    pub tool_batches: BTreeMap<ToolBatchId, ActiveToolBatch>,
    pub completed_tool_batches: BTreeMap<ToolBatchId, CompletedToolBatch>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notify_on_terminal: Vec<RunTerminalNotifyIntent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub running_commands_question: Option<crate::RunningCommandsQuestion>,
}

/// Overflow retry bookkeeping belongs to one run and survives its turn boundaries.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextRecoveryState {
    pub attempts: u32,
    pub recovery_attempted_turn_id: Option<TurnId>,
}

impl ActiveRun {
    pub fn needs_preparation(&self) -> bool {
        self.status == RunStatus::Running && self.awaiting_preparation
    }

    pub fn open_interactions(&self) -> impl Iterator<Item = &InteractionRecord> {
        self.interactions
            .values()
            .filter(|record| record.status == InteractionStatus::Open)
    }

    /// The retained steering batch accepted under this submission id.
    pub fn steering_for_submission(&self, submission_id: &SubmissionId) -> Option<&SteeringBatch> {
        self.steering
            .iter()
            .find(|steering| steering.submission_id == *submission_id)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "contract", derive(schemars::JsonSchema))]
pub enum RunStatus {
    Running,
    Parked,
    Cancelling,
    Completed,
    Failed,
    Cancelled,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunRecord {
    pub run_id: RunId,
    pub status: RunStatus,
    pub submission_id: Option<SubmissionId>,
    /// Digest of the accepted submission payload, kept after the full input is
    /// dropped so duplicate submissions can still be checked for equality
    /// against finished runs.
    pub submission_digest: u64,
    /// Accepted source retained as scalar metadata and CAS references only;
    /// resolved content never enters reducer state.
    pub source: RunSource,
    pub first_seq: EventSeq,
    pub terminal_seq: EventSeq,
    pub accepted_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at_ms: Option<u64>,
    pub finished_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<LlmUsage>,
    pub output: Option<crate::ContentRef>,
    pub failure: Option<RunFailure>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notify_on_terminal: Vec<RunTerminalNotifyIntent>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AwaitSpec {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub promise_ids: Vec<PromiseId>,
    pub mode: AwaitMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline_at_ms: Option<u64>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AwaitMode {
    #[default]
    All,
    Any,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParkedToolBatch {
    pub batch_id: ToolBatchId,
    pub suspension: ToolBatchSuspension,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum ToolBatchSuspension {
    AwaitTool {
        call_id: ToolCallId,
        spec: AwaitSpec,
    },
    JoinedWorkflowCalls {
        calls: Vec<JoinedWorkflowCall>,
        spec: AwaitSpec,
    },
}

impl ToolBatchSuspension {
    pub fn spec(&self) -> &AwaitSpec {
        match self {
            Self::AwaitTool { spec, .. } | Self::JoinedWorkflowCalls { spec, .. } => spec,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JoinedWorkflowCall {
    pub call_id: ToolCallId,
    pub invocation_id: crate::WorkflowToolInvocationId,
    pub promise_id: PromiseId,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnparkToolBatchCommand {
    pub run_id: RunId,
    pub batch_id: ToolBatchId,
    pub claim: AwaitOutcome,
    pub claim_observed_at_ms: u64,
    pub output: ToolBatchUnparkOutput,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum ToolBatchUnparkOutput {
    AwaitTool {
        /// The structured results.
        result_ref: BlobRef,
        /// How the model reads them; the structured results themselves if absent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        visible_ref: Option<BlobRef>,
        /// Context the awaited results supply beyond the combined result
        /// itself, appended after it in this order. Prepared by the runtime,
        /// which reads the payloads; the reducer only validates and records.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        additional_context: Vec<crate::ContextEntryInput>,
        /// Runtime-prepared result metadata, recorded without interpretation.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        attachments: Vec<crate::Attachment>,
        /// The promises whose end this result shows. One that ended after the
        /// result was prepared is not among them.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        delivered: Vec<PromiseId>,
    },
    JoinedWorkflowCalls {
        /// Context per joined promise, appended after that promise's call
        /// result. Joined calls complete separately, so supplements keep
        /// their promise association.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        additional_context: Vec<PromiseContextEntries>,
    },
}

/// Context entries and metadata one resolved promise supplies beside its result.
/// These have the same shape as ordinary tool results. Their interpretation
/// belongs to the runtime; the reducer owns promise status, call association,
/// and order.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromiseContextEntries {
    pub promise_id: PromiseId,
    pub entries: Vec<crate::ContextEntryInput>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<crate::Attachment>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunFailure {
    pub kind: RunFailureKind,
    pub message_ref: Option<BlobRef>,
    /// The context entries a rejected request's failure is about, as the rejected
    /// turn recorded them. Empty when the runtime attributed none, and for every
    /// kind but `RequestRejected`. They name entries by id only: an entry may have
    /// left the active context since, as rejected input does before its run fails.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub entry_ids: Vec<ContextEntryId>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcceptedRunEvent {
    pub run_id: RunId,
    pub submission_id: Option<SubmissionId>,
    pub source: RunSource,
    pub run_config: RunConfig,
    /// What is known about this run's model: its input limit, the input types it
    /// reads, and its setting defaults. Empty for a run that is prepared at its start,
    /// because [`Event::Prepared`] brings them then. A fact about the run rather than a
    /// request from its caller, so it sits beside `run_config` and out of submission
    /// identity. Absent facts are unknown. A session that declares a limit for this
    /// model gets no resolved limit here. Flattened, so runs recorded when the limit was
    /// the only fact decode with just that.
    #[serde(flatten)]
    pub model_facts: RunModelFacts,
    /// The run waits for [`Event::Prepared`] once it has started. Absent for runs that
    /// were ready when they were accepted, as all of them were once.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub prepare_at_start: bool,
    pub config_revision: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notify_on_terminal: Vec<RunTerminalNotifyIntent>,
    /// Who asked, as the API boundary attributed the request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_by: Option<crate::Attribution>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunRequestCommand {
    pub submission_id: Option<SubmissionId>,
    pub source: RunRequestSource,
    pub run_config: RunConfig,
    /// As on [`AcceptedRunEvent`], for a host that knows them already. Out of
    /// submission identity.
    #[serde(flatten)]
    pub model_facts: RunModelFacts,
    /// As on [`AcceptedRunEvent`]. The host sets it if it looks up what a run needs, and
    /// then sends [`crate::CoreAgentCommand::PrepareRun`] once the run has started.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub prepare_at_start: bool,
    /// Cross-session notify-intents recorded at admission: on this run's
    /// terminal event, signal each holder workflow with its token (the
    /// holder-side promise id). The edge event is the subscription.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notify_on_terminal: Vec<RunTerminalNotifyIntent>,
    /// Who asked, as the API boundary attributed the request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_by: Option<crate::Attribution>,
}

/// One log-backed notify-intent attached to a run: recorded by the event that
/// creates the edge (spawn admission), rebuilt with the run at bootstrap,
/// including after the observed session's own continue-as-new.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunTerminalNotifyIntent {
    pub holder_workflow_id: String,
    pub token: String,
}

/// Every run starts from explicit input entries. The tagged single-variant
/// encoding keeps the wire shape (`{"type":"input",...}`) stable for any
/// future source kind without a migration of stored accepted events.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "type")]
pub enum RunRequestSource {
    Input { input: Vec<ContextEntryInput> },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "type")]
pub enum RunSource {
    Input {
        input: Vec<ContextEntryInput>,
    },
    /// Accepted with settlement. Holds its own refs so promise pruning cannot
    /// lose the result before the host prepares this run.
    DetachedPromise {
        promise_id: PromiseId,
        status: crate::PromiseStatus,
        payload_ref: Option<BlobRef>,
        error_ref: Option<BlobRef>,
    },
}

impl RunRequestSource {
    pub fn input(&self) -> &[ContextEntryInput] {
        match self {
            Self::Input { input } => input,
        }
    }
}

impl RunSource {
    pub fn input(&self) -> &[ContextEntryInput] {
        match self {
            Self::DetachedPromise { .. } => &[],
            Self::Input { input } => input,
        }
    }

    /// Whether this accepted source matches a client-requested source.
    pub fn matches_request(&self, request: &RunRequestSource) -> bool {
        match (self, request) {
            (Self::DetachedPromise { .. }, _) => false,
            (Self::Input { input }, RunRequestSource::Input { input: requested }) => {
                input == requested
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunFailureKind {
    /// The context no longer fits the model, or holds too many entries to keep
    /// running, and compaction did not bring it down.
    ContextFailure,
    /// The provider or the path to it failed the generation.
    ModelFailure,
    /// The request was rejected as invalid or too large. The failure message is
    /// the rejection word for word: the provider's own text, or the runtime's
    /// when it refused to send what the run brought.
    RequestRejected,
    /// The provider cut the generation off at its output cap.
    OutputTruncated,
    /// The provider refused the generation or filtered its content.
    ContentFiltered,
    /// The run needed another turn and its turn limit allowed none.
    LimitExceeded,
    /// The harness refused a step of this run because of what the session holds.
    /// The message is the refusal's own text. One run was lost to it, so this
    /// usually means a harness bug or a configuration only the run could reveal.
    Internal,
}

pub type RunEvent = Event;

/// Failure message of a run the harness refused when its real message could not
/// be stored. Every runtime must guarantee the matching blob exists via
/// [`crate::storage::ensure_harness_blobs`].
pub const RUN_INTERNAL_FAILURE_CONTENT: &str =
    "the run failed on an internal error and its message could not be recorded\n";

pub fn run_internal_failure_ref() -> BlobRef {
    BlobRef::from_bytes(RUN_INTERNAL_FAILURE_CONTENT.as_bytes())
}

/// Failure message of a run stopped by its turn limit. Every runtime must
/// guarantee the matching blob exists via [`crate::storage::ensure_harness_blobs`].
pub const TURN_LIMIT_FAILURE_CONTENT: &str =
    "the run used every turn its maxTurns limit allows before the model finished\n";

pub fn turn_limit_failure_ref() -> BlobRef {
    BlobRef::from_bytes(TURN_LIMIT_FAILURE_CONTENT.as_bytes())
}

/// Failure message of a run whose context would not fit when no message came with
/// the overflow: compaction was disabled, had nothing left to remove, or ran out of
/// attempts or failed.
pub const CONTEXT_LIMIT_FAILURE_CONTENT: &str =
    "the context is larger than the model accepts and compaction did not make it fit\n";

pub fn context_limit_failure_ref() -> BlobRef {
    BlobRef::from_bytes(CONTEXT_LIMIT_FAILURE_CONTENT.as_bytes())
}

/// Failure message of a run stopped at the structural limit on active entries.
pub const ENTRY_GUARD_FAILURE_CONTENT: &str = "the session holds too many context entries to keep running and compaction did not bring them down; enable compaction or run it for this session\n";

pub fn entry_guard_failure_ref() -> BlobRef {
    BlobRef::from_bytes(ENTRY_GUARD_FAILURE_CONTENT.as_bytes())
}

/// Failure message of a generation the provider cancelled while nobody had asked
/// for that. A cancel someone asked for ends the run as cancelled, not failed.
pub const PROVIDER_CANCELLED_FAILURE_CONTENT: &str =
    "the provider cancelled the generation before it finished\n";

pub fn provider_cancelled_failure_ref() -> BlobRef {
    BlobRef::from_bytes(PROVIDER_CANCELLED_FAILURE_CONTENT.as_bytes())
}

/// Failure message of a truncated generation whose result carried none.
pub const OUTPUT_TRUNCATED_FAILURE_CONTENT: &str =
    "the provider cut the response off at its output limit\n";

pub fn output_truncated_failure_ref() -> BlobRef {
    BlobRef::from_bytes(OUTPUT_TRUNCATED_FAILURE_CONTENT.as_bytes())
}

/// Failure message of a filtered generation whose result carried none.
pub const CONTENT_FILTERED_FAILURE_CONTENT: &str =
    "the provider refused the request or filtered the response\n";

pub fn content_filtered_failure_ref() -> BlobRef {
    BlobRef::from_bytes(CONTENT_FILTERED_FAILURE_CONTENT.as_bytes())
}

/// Terminal run records state keeps. Older ones are read back from the log, and a
/// retried submission is only recognized against these.
pub const MAX_RETAINED_TERMINAL_RUNS: usize = 256;

/// Steering batches an active run keeps. A batch no model has answered yet stays
/// whatever its age: it may still be carried for the first time, or withdrawn if
/// the request carrying it is rejected.
pub const MAX_RETAINED_STEERING_BATCHES: usize = 64;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RunsState {
    /// Preparing a detached run replaces its source with the input it stands for. Its
    /// receipt still describes what was accepted, including after a checkpoint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prepared_submission_digest: Option<u64>,
    pub active: Option<ActiveRun>,
    pub queued: Vec<AcceptedRun>,
    /// Most recently terminal last. Run ids need not be in order: a queued run can
    /// be cancelled while an older one is still active.
    pub finished: Vec<RunRecord>,
    /// The highest run id dropped from `finished`, so readers know the log holds
    /// runs that state no longer does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pruned_through: Option<RunId>,
}

impl RunsState {
    /// No run is under way: there is none, or the active one has started and waits for
    /// its preparation. Only then may the configuration of a session change.
    pub fn between_runs(&self) -> bool {
        match &self.active {
            Some(run) => run.needs_preparation(),
            None => self.queued.is_empty(),
        }
    }

    /// The run reached a terminal state and only the log still holds it.
    pub fn is_pruned(&self, run_id: RunId) -> bool {
        self.pruned_through.is_some_and(|through| run_id <= through)
            && !self.finished.iter().any(|run| run.run_id == run_id)
            && !self.queued.iter().any(|run| run.run_id == run_id)
            && self.active.as_ref().is_none_or(|run| run.run_id != run_id)
    }
}

pub fn plan_next(state: &CoreAgentState) -> Result<Vec<CoreAgentEventProposal>, PlanningError> {
    if state.context.compaction.is_pending()
        || (state.context.compaction.is_queued()
            && crate::core::components::context::compaction_safe_boundary(state))
    {
        return Ok(Vec::new());
    }
    if state.lifecycle.status != CoreAgentStatus::Open {
        return Ok(Vec::new());
    }

    if let Some(active_run) = state.runs.active.as_ref() {
        if active_run.active_turn_id.is_none() && active_run.active_tool_batch_id.is_none() {
            // A cancelling run whose in-flight work has drained is terminal
            // at once: client cancels never fan out a farewell LLM turn. A
            // completed tool-call turn whose batch has not started yet is
            // left to the tooling planner first, so its calls get cancelled
            // results before the run ends.
            if active_run.status == RunStatus::Cancelling
                && !has_unstarted_tool_call_turn(active_run)
            {
                // A cancel can land between a rejection and this pass. The input the
                // provider refused is withdrawn first all the same.
                if crate::core::components::context::has_rejected_input_to_withdraw(
                    state, active_run,
                ) {
                    return Ok(Vec::new());
                }
                let joins = CoreAgentJoins {
                    run_id: Some(active_run.run_id),
                    ..CoreAgentJoins::default()
                };
                let input = crate::core::components::context::cancelled_input_proposal(
                    state,
                    active_run,
                    state.context.revision,
                )?;
                return Ok(input
                    .into_iter()
                    .chain([CoreAgentEventProposal::new(
                        joins,
                        CoreAgentEvent::Run(Event::Cancelled {
                            run_id: active_run.run_id,
                        }),
                    )])
                    .collect());
            }
            let question = running_command::question_proposals(state, active_run)?;
            if !question.is_empty() {
                return Ok(question);
            }
            if active_run.status == RunStatus::Running
                && let Some(proposal) = terminal_run_proposal(state, active_run)?
            {
                return Ok(vec![proposal]);
            }
            // Accepted steering gets written down first, as for any failing run, and
            // rejected input is withdrawn first: that run fails as rejected.
            if entry_guard(state, active_run) == EntryGuard::FailRun
                && !has_unmaterialized_steering(active_run)
                && !crate::core::components::context::has_rejected_input_to_withdraw(
                    state, active_run,
                )
            {
                return Ok(vec![CoreAgentEventProposal::new(
                    CoreAgentJoins {
                        run_id: Some(active_run.run_id),
                        ..CoreAgentJoins::default()
                    },
                    CoreAgentEvent::Run(Event::Failed {
                        run_id: active_run.run_id,
                        failure: RunFailure {
                            kind: RunFailureKind::ContextFailure,
                            message_ref: Some(entry_guard_failure_ref()),
                            entry_ids: Vec::new(),
                        },
                    }),
                )]);
            }
        }
        return Ok(Vec::new());
    }

    let Some(queued) = state.runs.queued.first() else {
        return Ok(Vec::new());
    };

    let joins = CoreAgentJoins {
        run_id: Some(queued.run_id),
        submission_id: queued.submission_id.clone(),
        ..CoreAgentJoins::default()
    };
    let kind = CoreAgentEvent::Run(Event::Started {
        run_id: queued.run_id,
    });

    Ok(vec![CoreAgentEventProposal::new(joins, kind)])
}

/// The run has started every turn it may. Without a limit it is unbounded.
pub(crate) fn turn_limit_reached(active_run: &ActiveRun) -> bool {
    active_run
        .run_config
        .max_turns
        .is_some_and(|limit| active_run.turn_count >= limit)
}

/// The failure of a run that needs another turn and has none left. A completed
/// tool-call turn whose batch has not started is left to the tooling planner, so
/// every call has its result before the run ends.
fn turn_limit_failure(active_run: &ActiveRun) -> Option<CoreAgentEvent> {
    (turn_limit_reached(active_run) && !has_unstarted_tool_call_turn(active_run)).then(|| {
        CoreAgentEvent::Run(Event::Failed {
            run_id: active_run.run_id,
            failure: RunFailure {
                kind: RunFailureKind::LimitExceeded,
                message_ref: Some(turn_limit_failure_ref()),
                entry_ids: Vec::new(),
            },
        })
    })
}

/// Steering the model has not seen yet: a batch no turn has consumed. A
/// final-output turn does not end a run while such steering exists — the
/// run gets one more turn that carries it, so "steer" never silently does
/// nothing on a single-turn answer. With no turn left the run fails at its limit
/// instead, and the steering reaches the next run.
pub(crate) fn has_unconsumed_steering(active_run: &ActiveRun) -> bool {
    active_run
        .steering
        .iter()
        .any(|steering| steering.consumed_by_turn_id.is_none())
}

/// A turn of this run just ended with an outcome that
/// [delivers](TurnOutcome::delivers_carried_input) what its request carried. Every
/// request renders the whole active context, so that is the run's input and each
/// steering batch some turn has consumed: consumption is recorded when a request is
/// planned, and steering is only written to the context between turns.
pub(crate) fn mark_carried_input_delivered(active_run: &mut ActiveRun) {
    if active_run.input_consumed_by_turn_id.is_some() {
        active_run.input_delivered = true;
    }
    for steering in &mut active_run.steering {
        if steering.consumed_by_turn_id.is_some() {
            steering.delivered = true;
        }
    }
}

/// Steering accepted but not yet in context. Unlike [`has_unconsumed_steering`],
/// this is about the record and not the model: entries in context survive the run.
pub(crate) fn has_unmaterialized_steering(active_run: &ActiveRun) -> bool {
    active_run
        .steering
        .iter()
        .any(|steering| steering.entry_ids.len() < steering.input.len())
}

fn terminal_run_proposal(
    state: &CoreAgentState,
    active_run: &ActiveRun,
) -> Result<Option<CoreAgentEventProposal>, PlanningError> {
    let Some((turn_id, turn)) = active_run.turns.iter().next_back() else {
        return Ok(None);
    };
    let kind = match (&turn.status, turn.outcome.as_ref()) {
        (TurnStatus::Completed, Some(TurnOutcome::ContextLimit { failure_ref }))
            if !state.context.compaction.is_pending()
                && active_run.context_recovery.recovery_attempted_turn_id != Some(turn.turn_id)
                && (!crate::core::components::context::compaction_enabled(state)
                    || active_run.context_recovery.attempts
                        >= crate::core::components::context::MAX_CONTEXT_RECOVERY_ATTEMPTS
                    || crate::core::components::context::standalone_prefix_ids(state)
                        .is_empty()) =>
        {
            Some(CoreAgentEvent::Run(Event::Failed {
                run_id: active_run.run_id,
                failure: RunFailure {
                    kind: RunFailureKind::ContextFailure,
                    message_ref: failure_ref
                        .clone()
                        .or_else(|| Some(context_limit_failure_ref())),
                    entry_ids: Vec::new(),
                },
            }))
        }
        (TurnStatus::Completed, Some(TurnOutcome::FinalOutput { .. }))
            if has_unconsumed_steering(active_run) =>
        {
            turn_limit_failure(active_run)
        }
        (TurnStatus::Completed, Some(TurnOutcome::FinalOutput { .. }))
            if running_command::question_is_unanswered(active_run, *turn_id) =>
        {
            None
        }
        (TurnStatus::Completed, Some(TurnOutcome::FinalOutput { output })) => {
            Some(CoreAgentEvent::Run(Event::Completed {
                run_id: active_run.run_id,
                output: running_command::run_output(active_run, output.clone()),
            }))
        }
        (TurnStatus::Completed, Some(TurnOutcome::ToolCallsQueued))
            if running_command::question_is_settled(active_run, *turn_id) =>
        {
            Some(CoreAgentEvent::Run(Event::Completed {
                run_id: active_run.run_id,
                output: running_command::run_output(active_run, None),
            }))
        }
        (TurnStatus::Failed, Some(TurnOutcome::Failed { failure_ref })) => {
            // The finish names the cause whichever status the adapter reported it with.
            let finish = turn.facts.as_ref().map(|facts| &facts.finish);
            let (kind, fallback) = match finish {
                Some(LlmFinish::Length) => (
                    RunFailureKind::OutputTruncated,
                    output_truncated_failure_ref(),
                ),
                Some(LlmFinish::ContentFilter) => (
                    RunFailureKind::ContentFiltered,
                    content_filtered_failure_ref(),
                ),
                _ => (
                    RunFailureKind::ModelFailure,
                    crate::llm_runtime_boundary_failure_ref(),
                ),
            };
            Some(CoreAgentEvent::Run(Event::Failed {
                run_id: active_run.run_id,
                failure: RunFailure {
                    kind,
                    message_ref: Some(failure_ref.clone().unwrap_or(fallback)),
                    entry_ids: Vec::new(),
                },
            }))
        }
        (
            TurnStatus::Failed,
            Some(TurnOutcome::Rejected {
                failure_ref,
                entry_ids,
            }),
        ) => Some(CoreAgentEvent::Run(Event::Failed {
            run_id: active_run.run_id,
            failure: RunFailure {
                kind: RunFailureKind::RequestRejected,
                message_ref: failure_ref
                    .clone()
                    .or_else(|| Some(crate::llm_runtime_boundary_failure_ref())),
                entry_ids: entry_ids.clone(),
            },
        })),
        // Only an active run gets here: a run being cancelled ends as cancelled
        // before this planner looks. So nobody asked for this, and run status alone
        // keeps saying whether someone cancelled.
        (TurnStatus::Cancelled, Some(TurnOutcome::Cancelled)) => {
            Some(CoreAgentEvent::Run(Event::Failed {
                run_id: active_run.run_id,
                failure: RunFailure {
                    kind: RunFailureKind::ModelFailure,
                    message_ref: Some(provider_cancelled_failure_ref()),
                    entry_ids: Vec::new(),
                },
            }))
        }
        (
            TurnStatus::Completed,
            Some(
                TurnOutcome::ToolCallsQueued
                | TurnOutcome::ContextLimit { .. }
                | TurnOutcome::ApprovalsRequested,
            ),
        ) => turn_limit_failure(active_run),
        (
            TurnStatus::Failed | TurnStatus::Cancelled,
            Some(
                TurnOutcome::ToolCallsQueued
                | TurnOutcome::ContextLimit { .. }
                | TurnOutcome::ApprovalsRequested,
            ),
        ) => {
            return Err(DomainError::InvariantViolation(format!(
                "turn {} status {:?} does not match outcome {:?}",
                turn_id, turn.status, turn.outcome
            ))
            .into());
        }
        (
            TurnStatus::Completed | TurnStatus::Failed | TurnStatus::Cancelled,
            Some(
                TurnOutcome::FinalOutput { .. }
                | TurnOutcome::Failed { .. }
                | TurnOutcome::Rejected { .. }
                | TurnOutcome::Cancelled,
            ),
        ) => {
            return Err(DomainError::InvariantViolation(format!(
                "turn {} status {:?} does not match outcome {:?}",
                turn_id, turn.status, turn.outcome
            ))
            .into());
        }
        (TurnStatus::Completed | TurnStatus::Failed | TurnStatus::Cancelled, None) => {
            return Err(DomainError::InvariantViolation(format!(
                "terminal turn {} is missing outcome",
                turn_id
            ))
            .into());
        }
        _ => None,
    };

    // The API acknowledged this steering, so a failing run writes it down first and
    // the next run sees it as history. The context planner runs next and no turn
    // starts in between. Only a cancelled run drops it, which never comes through
    // here: the caller asked for this to stop.
    //
    // Input the provider rejected goes the other way for the same reason: the next
    // run must not inherit a request no provider will take. The context planner
    // withdraws it first, and this failure is proposed on the pass after.
    if matches!(&kind, Some(CoreAgentEvent::Run(Event::Failed { .. })))
        && (has_unmaterialized_steering(active_run)
            || crate::core::components::context::has_rejected_input_to_withdraw(state, active_run))
    {
        return Ok(None);
    }
    let kind = match kind {
        Some(CoreAgentEvent::Run(Event::Failed { run_id, failure })) => {
            let answered = running_command::standing_answer(active_run, &failure.kind);
            Some(CoreAgentEvent::Run(match answered {
                Some(question) => Event::Completed {
                    run_id,
                    output: question.answer.clone(),
                },
                None => Event::Failed { run_id, failure },
            }))
        }
        kind => kind,
    };

    Ok(kind.map(|kind| {
        CoreAgentEventProposal::new(
            CoreAgentJoins {
                run_id: Some(active_run.run_id),
                turn_id: Some(*turn_id),
                ..CoreAgentJoins::default()
            },
            kind,
        )
    }))
}

/// True when a completed tool-call turn has no tool batch yet (active or
/// completed); the tooling planner owns the next step for that run. No later turn
/// can start until that batch exists, so only the latest turn can be in this state.
pub(crate) fn has_unstarted_tool_call_turn(active_run: &ActiveRun) -> bool {
    active_run
        .turns
        .iter()
        .next_back()
        .is_some_and(|(turn_id, turn)| {
            turn.status == TurnStatus::Completed
                && turn.outcome == Some(TurnOutcome::ToolCallsQueued)
                && turn
                    .facts
                    .as_ref()
                    .is_some_and(|facts| !facts.tool_calls.is_empty())
                && !active_run
                    .tool_batches
                    .values()
                    .any(|batch| batch.turn_id == *turn_id)
                && !active_run
                    .completed_tool_batches
                    .values()
                    .next_back()
                    .is_some_and(|batch| batch.turn_id == *turn_id)
        })
}

pub(crate) fn latest_turn_is_terminal_run_outcome(
    state: &CoreAgentState,
    active_run: &ActiveRun,
) -> Result<bool, PlanningError> {
    Ok(terminal_run_proposal(state, active_run)?.is_some())
}

pub(crate) fn apply_event(
    state: &mut CoreAgentState,
    event: &Event,
    seq: EventSeq,
    observed_at_ms: u64,
) -> Result<(), DomainError> {
    match event {
        Event::Accepted(accepted) => {
            let AcceptedRunEvent {
                run_id,
                submission_id,
                source,
                run_config,
                model_facts,
                prepare_at_start,
                config_revision,
                notify_on_terminal,
                requested_by: _,
            } = accepted;
            if state.lifecycle.status != CoreAgentStatus::Open {
                return Err(DomainError::InvariantViolation(
                    "runs can only be accepted while session is open".into(),
                ));
            }
            if *config_revision != state.lifecycle.config_revision {
                return Err(DomainError::InvariantViolation(format!(
                    "accepted run config revision {} does not match session revision {}",
                    config_revision, state.lifecycle.config_revision
                )));
            }
            crate::core::components::config::validate_recorded_run_config(state, run_config)?;
            let expected_run_id =
                state.id_cursors.last_run_id.checked_add(1).ok_or_else(|| {
                    DomainError::InvariantViolation("run id cursor exhausted".into())
                })?;
            if run_id.as_u64() != expected_run_id {
                return Err(DomainError::InvariantViolation(format!(
                    "expected run id {}, got {}",
                    expected_run_id, run_id
                )));
            }
            state.runs.queued.push(AcceptedRun {
                run_id: *run_id,
                submission_id: submission_id.clone(),
                source: source.clone(),
                run_config: run_config.clone(),
                model_facts: model_facts.clone(),
                prepare_at_start: *prepare_at_start,
                config_revision: *config_revision,
                first_seq: seq,
                accepted_at_ms: observed_at_ms,
                notify_on_terminal: notify_on_terminal.clone(),
            });
            state.id_cursors.last_run_id = run_id.as_u64();
            Ok(())
        }
        Event::Started { run_id } => {
            if state.lifecycle.status != CoreAgentStatus::Open {
                return Err(DomainError::InvariantViolation(
                    "runs can only start while session is open".into(),
                ));
            }
            if state.runs.active.is_some() {
                return Err(DomainError::InvariantViolation(
                    "cannot start run while another run is active".into(),
                ));
            }

            let Some(queued) = state.runs.queued.first().cloned() else {
                return Err(DomainError::InvariantViolation(
                    "cannot start run without queued work".into(),
                ));
            };
            if queued.run_id != *run_id {
                return Err(DomainError::InvariantViolation(
                    "started run does not match first queued run".into(),
                ));
            }

            state.runs.queued.remove(0);
            // A detached result always has to be read first, also in logs from before
            // other runs were prepared at their start.
            let awaiting_preparation = queued.prepare_at_start
                || matches!(queued.source, RunSource::DetachedPromise { .. });
            state.runs.active = Some(ActiveRun {
                context_recovery: Default::default(),
                run_id: *run_id,
                status: RunStatus::Running,
                submission_id: queued.submission_id,
                source: queued.source,
                notify_on_terminal: queued.notify_on_terminal,
                input_entry_ids: Vec::new(),
                input_consumed_by_turn_id: None,
                input_delivered: false,
                run_config: queued.run_config,
                model_facts: queued.model_facts,
                awaiting_preparation,
                config_revision: queued.config_revision,
                first_seq: queued.first_seq,
                accepted_at_ms: queued.accepted_at_ms,
                started_at_ms: Some(observed_at_ms),
                usage: None,
                steering: Vec::new(),
                turns: BTreeMap::new(),
                turn_count: 0,
                entry_guard_attempted: false,
                active_turn_id: None,
                active_tool_batch_id: None,
                interactions: BTreeMap::new(),
                parked_tool_batch: None,
                tool_batches: BTreeMap::new(),
                completed_tool_batches: BTreeMap::new(),
                running_commands_question: None,
            });
            Ok(())
        }
        Event::Prepared {
            run_id,
            input,
            model_facts,
        } => {
            let config_revision = state.lifecycle.config_revision;
            let run = active_run_mut(state, *run_id)?;
            let detached = matches!(run.source, RunSource::DetachedPromise { .. });
            if !run.needs_preparation() || detached == input.is_empty() {
                return Err(DomainError::InvariantViolation(format!(
                    "invalid preparation for run {run_id}"
                )));
            }
            run.awaiting_preparation = false;
            run.model_facts = model_facts.clone();
            run.config_revision = config_revision;
            if detached {
                let digest = accepted_submission_digest(
                    &run.source,
                    &run.run_config,
                    &run.notify_on_terminal,
                );
                run.source = RunSource::Input {
                    input: input.clone(),
                };
                state.runs.prepared_submission_digest = Some(digest);
            }
            Ok(())
        }
        Event::SteeringAccepted {
            run_id,
            steering_id,
            submission_id,
            input,
            ..
        } => {
            let expected_steering_id = state
                .id_cursors
                .last_steering_id
                .checked_add(1)
                .ok_or_else(|| {
                    DomainError::InvariantViolation("steering id cursor exhausted".into())
                })?;
            if steering_id.as_u64() != expected_steering_id {
                return Err(DomainError::InvariantViolation(format!(
                    "expected steering id {}, got {}",
                    expected_steering_id, steering_id
                )));
            }
            let active_run = active_run_mut(state, *run_id)?;
            if !matches!(active_run.status, RunStatus::Running | RunStatus::Parked) {
                return Err(DomainError::InvariantViolation(
                    "steering can only be added to active or parked runs".into(),
                ));
            }
            active_run.steering.push(SteeringBatch {
                steering_id: *steering_id,
                submission_id: submission_id.clone(),
                input: input.clone(),
                entry_ids: Vec::new(),
                consumed_by_turn_id: None,
                delivered: false,
            });
            if let Some(question) = active_run.running_commands_question.as_mut() {
                question.continued = true;
                question.steered = true;
            }
            state.id_cursors.last_steering_id = steering_id.as_u64();
            Ok(())
        }
        Event::CancellationRequested { run_id, .. } => {
            let active_run = active_run_mut(state, *run_id)?;
            if !matches!(active_run.status, RunStatus::Running | RunStatus::Parked) {
                return Err(DomainError::InvariantViolation(
                    "only active or parked runs can request cancellation".into(),
                ));
            }
            active_run.status = RunStatus::Cancelling;
            Ok(())
        }
        Event::RunningCommandsRaised { run_id, .. } => {
            let active_run = active_run_mut(state, *run_id)?;
            let answer =
                active_run
                    .turns
                    .iter()
                    .next_back()
                    .and_then(|(turn_id, turn)| match &turn.outcome {
                        Some(TurnOutcome::FinalOutput { output }) => {
                            Some((*turn_id, output.clone()))
                        }
                        _ => None,
                    });
            let Some((turn_id, answer)) = answer else {
                return Err(DomainError::InvariantViolation(
                    "running commands are raised after an answer".into(),
                ));
            };
            if active_run.running_commands_question.is_some() {
                return Err(DomainError::InvariantViolation(
                    "running commands are raised once in a run".into(),
                ));
            }
            active_run.running_commands_question = Some(crate::RunningCommandsQuestion {
                turn_id,
                answer,
                continued: false,
                steered: false,
            });
            Ok(())
        }
        Event::Completed { run_id, output } => finish_active_run(
            state,
            *run_id,
            RunStatus::Completed,
            output.clone(),
            None,
            seq,
            observed_at_ms,
        ),
        Event::Failed { run_id, failure } => finish_active_run(
            state,
            *run_id,
            RunStatus::Failed,
            None,
            Some(failure.clone()),
            seq,
            observed_at_ms,
        ),
        Event::Cancelled { run_id } => {
            let Some(active_run) = state.runs.active.as_ref() else {
                return Err(DomainError::InvariantViolation("no active run".into()));
            };
            if active_run.status != RunStatus::Cancelling {
                return Err(DomainError::InvariantViolation(
                    "only cancelling runs can become cancelled".into(),
                ));
            }
            if active_run.active_turn_id.is_some() || active_run.active_tool_batch_id.is_some() {
                return Err(DomainError::InvariantViolation(
                    "cancellation requires drained active work".into(),
                ));
            }
            finish_active_run(
                state,
                *run_id,
                RunStatus::Cancelled,
                None,
                None,
                seq,
                observed_at_ms,
            )
        }
        Event::ForceCancelled { run_id } => {
            let Some(active_run) = state.runs.active.as_ref() else {
                return Err(DomainError::InvariantViolation("no active run".into()));
            };
            if !matches!(
                active_run.status,
                RunStatus::Running | RunStatus::Parked | RunStatus::Cancelling
            ) {
                return Err(DomainError::InvariantViolation(
                    "only non-terminal runs can be force-cancelled".into(),
                ));
            }
            finish_active_run(
                state,
                *run_id,
                RunStatus::Cancelled,
                None,
                None,
                seq,
                observed_at_ms,
            )
        }
        Event::QueuedCancelled { run_id, .. } => {
            let Some(position) = state
                .runs
                .queued
                .iter()
                .position(|queued| queued.run_id == *run_id)
            else {
                return Err(DomainError::InvariantViolation(format!(
                    "queued run {} not found",
                    run_id
                )));
            };
            let queued = state.runs.queued.remove(position);
            let submission_digest = accepted_submission_digest(
                &queued.source,
                &queued.run_config,
                &queued.notify_on_terminal,
            );
            state.runs.finished.push(RunRecord {
                run_id: queued.run_id,
                status: RunStatus::Cancelled,
                submission_id: queued.submission_id,
                submission_digest,
                source: compact_terminal_source(queued.source),
                first_seq: queued.first_seq,
                terminal_seq: seq,
                accepted_at_ms: queued.accepted_at_ms,
                started_at_ms: None,
                finished_at_ms: observed_at_ms,
                usage: None,
                output: None,
                failure: None,
                notify_on_terminal: queued.notify_on_terminal,
            });
            prune_terminal_run_records(&mut state.runs);
            Ok(())
        }
    }
}

/// Reduced state must not grow with the length of a run or a session, because the
/// whole of it crosses every continue-as-new. These records are bookkeeping and no
/// request is built from them, so dropping them changes nothing the model sees. The
/// log still holds all of it. A turn and its completed batch go together: a tool-call
/// turn with no batch reads as not yet started.
pub(crate) fn prune_settled_run_records(run: &mut ActiveRun) {
    let ActiveRun {
        turns,
        tool_batches,
        completed_tool_batches,
        ..
    } = run;
    let latest = turns.keys().next_back().copied();
    turns.retain(|turn_id, _| {
        Some(*turn_id) == latest || tool_batches.values().any(|batch| batch.turn_id == *turn_id)
    });
    completed_tool_batches.retain(|_, batch| turns.contains_key(&batch.turn_id));

    crate::core::components::interaction::prune_settled_interactions(run);

    let mut droppable = run
        .steering
        .len()
        .saturating_sub(MAX_RETAINED_STEERING_BATCHES);
    run.steering.retain(|steering| {
        let oldest = droppable > 0;
        droppable = droppable.saturating_sub(1);
        !oldest || steering.consumed_by_turn_id.is_none() || !steering.delivered
    });
}

/// The session-wide half of pruning, at batch completion and run terminal: no batch
/// is open at either, and a promise's own terminal event is never one of them.
pub(crate) fn prune_finished_work(state: &mut CoreAgentState) {
    crate::core::components::workflow_tool::prune_finished_invocations(state);
    crate::core::components::promise::prune_terminal_promises(state);
}

fn prune_terminal_run_records(runs: &mut RunsState) {
    let excess = runs
        .finished
        .len()
        .saturating_sub(MAX_RETAINED_TERMINAL_RUNS);
    runs.pruned_through = runs
        .finished
        .drain(..excess)
        .map(|run| run.run_id)
        .chain(runs.pruned_through)
        .max();
}

/// Rebuild a pruned run's terminal record from its entries in the log, as its
/// accepted, started and terminal events recorded it. `None` for a run that has no
/// terminal event. Usage was never on those events, so it stays absent here and
/// [`accumulate_run_usage`] totals it from a whole run.
pub fn run_record_from_entries(entries: &[crate::CoreAgentEntry]) -> Option<RunRecord> {
    let mut accepted = None;
    let mut prepared = None;
    let mut started_at_ms = None;
    let mut terminal = None;
    for entry in entries {
        let CoreAgentEvent::Run(event) = &entry.event else {
            continue;
        };
        let outcome = match event {
            Event::Accepted(event) => {
                accepted = Some((event, entry.position.seq, entry.observed_at_ms));
                continue;
            }
            Event::Prepared { input, .. } => {
                prepared = Some(input).filter(|input| !input.is_empty());
                continue;
            }
            Event::Started { .. } => {
                started_at_ms = Some(entry.observed_at_ms);
                continue;
            }
            Event::SteeringAccepted { .. }
            | Event::CancellationRequested { .. }
            | Event::RunningCommandsRaised { .. } => continue,
            Event::Completed { output, .. } => (RunStatus::Completed, output.clone(), None),
            Event::Failed { failure, .. } => (RunStatus::Failed, None, Some(failure.clone())),
            Event::Cancelled { .. }
            | Event::ForceCancelled { .. }
            | Event::QueuedCancelled { .. } => (RunStatus::Cancelled, None, None),
        };
        terminal = Some((outcome, entry.position.seq, entry.observed_at_ms));
    }
    let (accepted, first_seq, accepted_at_ms) = accepted?;
    let ((status, output, failure), terminal_seq, finished_at_ms) = terminal?;
    Some(RunRecord {
        run_id: accepted.run_id,
        status,
        submission_id: accepted.submission_id.clone(),
        submission_digest: accepted_submission_digest(
            &accepted.source,
            &accepted.run_config,
            &accepted.notify_on_terminal,
        ),
        source: compact_terminal_source(match prepared {
            Some(input) => RunSource::Input {
                input: input.clone(),
            },
            None => accepted.source.clone(),
        }),
        first_seq,
        terminal_seq,
        accepted_at_ms,
        started_at_ms,
        finished_at_ms,
        usage: None,
        output,
        failure,
        notify_on_terminal: accepted.notify_on_terminal.clone(),
    })
}

/// Add what this log entry reports to a run's generation total, for a reader that does
/// not keep the entries. A compaction during the run counted towards the run's usage in
/// state, but its events carry no run join, so this total leaves it out.
pub fn accumulate_run_usage(total: &mut Option<LlmUsage>, entry: &crate::CoreAgentEntry) {
    if let CoreAgentEvent::Turn(crate::TurnEvent::GenerationCompleted { facts, .. }) = &entry.event
        && let Some(usage) = &facts.usage
    {
        crate::core::components::turn::accumulate_usage(total, usage);
    }
}

/// Outcome of matching a submission id against runs or consumed messages
/// already in session state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SubmissionMatch {
    /// Same submission id with the same command kind and payload: the command
    /// is a retry and admits as an idempotent no-op.
    Identical,
    /// Same submission id but different command kind or payload: a client
    /// bug, rejected.
    Different,
}

pub(crate) fn match_existing_run_submission(
    state: &CoreAgentState,
    submission_id: &SubmissionId,
    source: &RunRequestSource,
    run_config: &RunConfig,
    notify_on_terminal: &[RunTerminalNotifyIntent],
) -> Option<SubmissionMatch> {
    if let Some(active) = state
        .runs
        .active
        .as_ref()
        .filter(|run| run.submission_id.as_ref() == Some(submission_id))
    {
        return Some(
            if state.runs.prepared_submission_digest.is_none()
                && active.source.matches_request(source)
                && &active.run_config == run_config
                && active.notify_on_terminal == notify_on_terminal
            {
                SubmissionMatch::Identical
            } else {
                SubmissionMatch::Different
            },
        );
    }
    if let Some(queued) = state
        .runs
        .queued
        .iter()
        .find(|run| run.submission_id.as_ref() == Some(submission_id))
    {
        return Some(
            if queued.source.matches_request(source)
                && &queued.run_config == run_config
                && queued.notify_on_terminal == notify_on_terminal
            {
                SubmissionMatch::Identical
            } else {
                SubmissionMatch::Different
            },
        );
    }
    if let Some(finished) = state
        .runs
        .finished
        .iter()
        .find(|run| run.submission_id.as_ref() == Some(submission_id))
    {
        // Finished runs keep only a digest of their accepted source/config.
        return Some(
            if finished.submission_digest
                == request_run_submission_digest(source, run_config, notify_on_terminal)
            {
                SubmissionMatch::Identical
            } else {
                SubmissionMatch::Different
            },
        );
    }
    None
}

/// Deterministic digest of a request-run submission's payload. FNV-1a over
/// the serde_json encoding; collision resistance is not a goal — this guards
/// against client bugs, not adversaries.
pub fn request_run_submission_digest(
    source: &RunRequestSource,
    run_config: &RunConfig,
    notify_on_terminal: &[RunTerminalNotifyIntent],
) -> u64 {
    submission_digest_json(&("request_run", source, run_config, notify_on_terminal))
}

fn submission_digest_json<T: Serialize>(payload: &T) -> u64 {
    const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;
    let bytes = serde_json::to_vec(payload).expect("submission payload serializes to JSON");
    let mut hash = FNV_OFFSET;
    for byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}

// Input has the same tagged encoding as RunRequestSource::Input. Detached
// acceptances retain their distinct identity even if the prepared text matches.
fn accepted_submission_digest(
    source: &RunSource,
    run_config: &RunConfig,
    notify_on_terminal: &[RunTerminalNotifyIntent],
) -> u64 {
    submission_digest_json(&("request_run", source, run_config, notify_on_terminal))
}

pub(crate) fn active_run_mut(
    state: &mut CoreAgentState,
    run_id: RunId,
) -> Result<&mut ActiveRun, DomainError> {
    let Some(active_run) = state.runs.active.as_mut() else {
        return Err(DomainError::InvariantViolation("no active run".into()));
    };
    if active_run.run_id != run_id {
        return Err(DomainError::InvariantViolation(format!(
            "event run id {} does not match active run {}",
            run_id, active_run.run_id
        )));
    }
    Ok(active_run)
}

pub(crate) fn active_run_ref(
    state: &CoreAgentState,
    run_id: RunId,
) -> Result<&ActiveRun, DomainError> {
    let Some(active_run) = state.runs.active.as_ref() else {
        return Err(DomainError::InvariantViolation("no active run".into()));
    };
    if active_run.run_id != run_id {
        return Err(DomainError::InvariantViolation(format!(
            "event run id {} does not match active run {}",
            run_id, active_run.run_id
        )));
    }
    Ok(active_run)
}

fn finish_active_run(
    state: &mut CoreAgentState,
    run_id: RunId,
    status: RunStatus,
    output: Option<crate::ContentRef>,
    failure: Option<RunFailure>,
    terminal_seq: EventSeq,
    finished_at_ms: u64,
) -> Result<(), DomainError> {
    let Some(active_run) = state.runs.active.as_ref() else {
        return Err(DomainError::InvariantViolation("no active run".into()));
    };
    if active_run.run_id != run_id {
        return Err(DomainError::InvariantViolation(format!(
            "event run id {} does not match active run {}",
            run_id, active_run.run_id
        )));
    }
    super::code_tool::interrupt_code_tools_for_run(state, run_id);
    let active_run = state
        .runs
        .active
        .take()
        .expect("active run checked before take");
    let submission_digest = state
        .runs
        .prepared_submission_digest
        .take()
        .unwrap_or_else(|| {
            accepted_submission_digest(
                &active_run.source,
                &active_run.run_config,
                &active_run.notify_on_terminal,
            )
        });
    state.runs.finished.push(RunRecord {
        run_id: active_run.run_id,
        status,
        submission_id: active_run.submission_id,
        submission_digest,
        source: compact_terminal_source(active_run.source),
        first_seq: active_run.first_seq,
        terminal_seq,
        accepted_at_ms: active_run.accepted_at_ms,
        started_at_ms: active_run.started_at_ms,
        finished_at_ms,
        usage: active_run.usage,
        output,
        failure,
        notify_on_terminal: active_run.notify_on_terminal,
    });
    prune_terminal_run_records(&mut state.runs);
    prune_finished_work(state);
    Ok(())
}

fn compact_terminal_source(mut source: RunSource) -> RunSource {
    let RunSource::Input { input } = &mut source else {
        return source;
    };
    for entry in input {
        // A media entry's preview is small and is the only name its record has.
        if !crate::media::is_media_content(&entry.content) {
            entry.preview = None;
        }
    }
    source
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;
    use crate::{ModelInputType, ModelSettingDefaults};

    fn accepted(model_facts: RunModelFacts) -> AcceptedRunEvent {
        AcceptedRunEvent {
            run_id: RunId::new(1),
            submission_id: None,
            source: RunSource::Input { input: Vec::new() },
            run_config: RunConfig::default(),
            model_facts,
            prepare_at_start: false,
            config_revision: 1,
            notify_on_terminal: Vec::new(),
            requested_by: None,
        }
    }

    #[test]
    fn an_accepted_run_event_from_before_model_facts_decodes_with_only_its_limit() {
        let recorded = serde_json::json!({
            "run_id": 1,
            "submission_id": null,
            "source": { "type": "input", "input": [] },
            "run_config": {},
            "input_limit_tokens": 200000,
            "config_revision": 1
        });
        let event: AcceptedRunEvent = serde_json::from_value(recorded.clone()).unwrap();
        assert_eq!(
            event.model_facts,
            RunModelFacts {
                input_limit_tokens: Some(200_000),
                ..RunModelFacts::default()
            }
        );
        assert_eq!(serde_json::to_value(&event).unwrap(), recorded);

        let without: AcceptedRunEvent = serde_json::from_value(serde_json::json!({
            "run_id": 1,
            "submission_id": null,
            "source": { "type": "input", "input": [] },
            "run_config": {},
            "config_revision": 1
        }))
        .unwrap();
        assert!(without.model_facts.is_empty());
    }

    #[test]
    fn model_facts_serialize_beside_run_config() {
        let event = accepted(RunModelFacts {
            input_limit_tokens: Some(64_000),
            input_types: Some(BTreeSet::from([ModelInputType::Text, ModelInputType::Pdf])),
            model_defaults: ModelSettingDefaults {
                reasoning_effort: Some("low".to_owned()),
                max_output_tokens: Some(4_096),
                compaction: Some(crate::CompactionPolicy::Disabled),
            },
        });
        let value = serde_json::to_value(&event).unwrap();
        assert_eq!(value["input_limit_tokens"], 64_000);
        assert_eq!(value["input_types"], serde_json::json!(["text", "pdf"]));
        assert_eq!(
            value["model_defaults"],
            serde_json::json!({
                "reasoning_effort": "low",
                "max_output_tokens": 4096,
                "compaction": { "mode": "disabled" }
            })
        );
        assert!(value.get("model_facts").is_none());
        let decoded: AcceptedRunEvent = serde_json::from_value(value).unwrap();
        assert_eq!(decoded, event);
    }
}
