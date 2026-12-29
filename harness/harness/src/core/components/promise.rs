use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::{BlobRef, CoreAgentState, DomainError, EnvironmentId, RunId};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "contract", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum AwaitOutcome {
    Terminal,
    Timeout,
    Cancelled,
    Interrupted,
}

/// Stable identifier for a promise: a session-scoped counter rendered as
/// `promise_<n>`, the same convention as `run_<n>`, so the model copies a
/// short handle rather than a digest. The harness hands every dispatch of a
/// tool batch a base above the session cursor (`ToolInvocationBatchRequest::
/// promise_id_base`); the executor numbers the promises it creates from that
/// base. Proposal building accepts a creation only at or above the batch's
/// base, and neither it nor the reducer accepts one twice. Producer correlation
/// lives on `PromiseSource`, not in the id.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "contract", derive(schemars::JsonSchema))]
pub struct PromiseId(String);

pub const PROMISE_ID_PREFIX: &str = "promise_";

#[derive(Clone, Debug, PartialEq, Eq, Error)]
#[error("promise id must use promise_<number> form: {value:?}")]
pub struct PromiseIdError {
    pub value: String,
}

impl PromiseId {
    pub fn from_number(number: u64) -> Self {
        Self(format!("{PROMISE_ID_PREFIX}{number}"))
    }

    pub fn try_new(value: impl Into<String>) -> Result<Self, PromiseIdError> {
        let value = value.into();
        match parse_promise_number(&value) {
            Some(_) => Ok(Self(value)),
            None => Err(PromiseIdError { value }),
        }
    }

    /// Trusted constructor for ids the harness minted itself; panics on a
    /// malformed value. Untrusted input (model arguments, emissions) goes
    /// through `try_new`.
    pub fn new(value: impl Into<String>) -> Self {
        Self::try_new(value).unwrap_or_else(|error| panic!("{error}"))
    }

    pub fn followup_submission_id(&self) -> crate::SubmissionId {
        let digest = BlobRef::from_bytes(format!("detached_promise:{self}").as_bytes());
        let suffix = digest
            .as_str()
            .strip_prefix("sha256:")
            .unwrap_or(digest.as_str());
        crate::SubmissionId::new(format!("detached_promise_{suffix:.32}"))
    }

    pub fn number(&self) -> u64 {
        parse_promise_number(&self.0).expect("promise id was validated at construction")
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

fn parse_promise_number(value: &str) -> Option<u64> {
    let digits = value.strip_prefix(PROMISE_ID_PREFIX)?;
    if digits.is_empty()
        || digits.len() > 20
        || !digits.bytes().all(|byte| byte.is_ascii_digit())
        || (digits.len() > 1 && digits.starts_with('0'))
    {
        return None;
    }
    digits.parse::<u64>().ok()
}

impl PartialOrd for PromiseId {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for PromiseId {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.number().cmp(&other.number())
    }
}

impl std::fmt::Display for PromiseId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl Serialize for PromiseId {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for PromiseId {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Self::try_new(value).map_err(serde::de::Error::custom)
    }
}

/// Hands out promise ids to the executors of one tool batch dispatch,
/// counting up from the batch's base. Executors of parallel calls share
/// one allocator; the order they draw in is not replayed, only the
/// recorded result is.
#[derive(Debug)]
pub struct PromiseIdAllocator {
    next: AtomicU64,
}

impl PromiseIdAllocator {
    pub fn new(base: u64) -> Self {
        Self {
            next: AtomicU64::new(base),
        }
    }

    pub fn allocate(&self) -> PromiseId {
        PromiseId::from_number(self.next.fetch_add(1, Ordering::Relaxed))
    }
}

/// What produces the resolution of a promise. Provider-native detail stays
/// opaque; the harness keeps only the facts needed for deterministic
/// branching and outward cancellation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum PromiseSource {
    /// A durable timer owned by the session workflow.
    Timer { fire_at_ms: u64 },
    /// One keyed completion promise of a workflow-tool invocation.
    /// `producer` is the only workflow authorized to resolve it: the
    /// admitted bound receiver, or the system-derived started execution.
    /// Whether cancellation targets a shared receiver or an owned execution
    /// is derived from the durable binding's target lifecycle, not from a
    /// second source variant.
    Workflow {
        producer_workflow_id: String,
        producer_workflow_kind: String,
        invocation_id: String,
        completion_key: String,
    },
    /// A command that was still running on a machine when its call returned. The
    /// owning session watches it; no workflow of its own stands behind it.
    Process {
        environment_id: EnvironmentId,
        /// The machine's name for the command, derived from the call that started it.
        process_id: String,
        /// The start of the command text, for people and for notes to the model.
        command: String,
    },
}

impl PromiseSource {
    pub fn is_process(&self) -> bool {
        matches!(self, Self::Process { .. })
    }
}

/// Ownership scope (structured concurrency): run-scoped promises auto-cancel
/// when their run reaches a terminal state; session-scoped (detached)
/// promises count as active work until the session closes, unless they were
/// detached without a follow-up.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum PromiseScope {
    Run { run_id: RunId },
    Session,
}

/// Who may control a Promise through model-facing concurrency tools.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromiseOwnership {
    /// The Promise ID may be exposed to and controlled by the model.
    Model,
    /// The runtime owns completion; the model may not await, cancel, or detach it.
    Runtime,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromiseStatus {
    Pending,
    Resolved,
    Failed,
    Cancelled,
}

impl PromiseStatus {
    pub fn is_terminal(self) -> bool {
        !matches!(self, PromiseStatus::Pending)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Promise {
    pub promise_id: PromiseId,
    pub source: PromiseSource,
    pub scope: PromiseScope,
    pub ownership: PromiseOwnership,
    pub status: PromiseStatus,
    /// Resolution payload (CAS ref); set only when `status == Resolved`.
    pub payload_ref: Option<BlobRef>,
    /// Failure detail (CAS ref); set only when `status == Failed`.
    pub error_ref: Option<BlobRef>,
    /// Harness-owned hard deadline, independent of any await.
    pub deadline_at_ms: Option<u64>,
    /// Whether a detached promise starts a follow-up run once it settles. One that
    /// does not is no work the session waits for: it neither keeps the session open
    /// nor is it watched, unless an await names it.
    #[serde(default = "notifies_by_default", skip_serializing_if = "is_true")]
    pub notify: bool,
    /// How the work ended, in a few words that follow its name: "finished with exit
    /// code 1". Set only when the producer said it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    /// The model has the result, or was told about it. Each result is delivered once.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub delivered: bool,
}

fn notifies_by_default() -> bool {
    true
}

fn is_true(value: &bool) -> bool {
    *value
}

impl Promise {
    /// Detached without a follow-up run: nobody waits for it.
    pub fn is_quiet(&self) -> bool {
        self.scope == PromiseScope::Session && !self.notify
    }

    /// A parked batch that named this promise already owns delivery.
    pub(crate) fn detached_run_source(
        &self,
        state: &CoreAgentState,
        event: &Event,
    ) -> Option<crate::RunSource> {
        if self.scope != PromiseScope::Session
            || !self.notify
            || state.lifecycle.status != crate::CoreAgentStatus::Open
        {
            return None;
        }
        if state
            .runs
            .active
            .as_ref()
            .and_then(|run| run.parked_tool_batch.as_ref())
            .is_some_and(|batch| {
                batch
                    .suspension
                    .spec()
                    .promise_ids
                    .contains(&self.promise_id)
            })
        {
            return None;
        }
        let (status, payload_ref, error_ref) = match event {
            Event::Resolved { payload_ref, .. } => {
                (PromiseStatus::Resolved, payload_ref.clone(), None)
            }
            Event::Failed { error_ref, .. } => (PromiseStatus::Failed, None, error_ref.clone()),
            Event::Cancelled { .. }
            | Event::Created { .. }
            | Event::Detached { .. }
            | Event::Delivered { .. } => {
                return None;
            }
        };
        Some(crate::RunSource::DetachedPromise {
            promise_id: self.promise_id.clone(),
            status,
            payload_ref,
            error_ref,
        })
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PromiseComponentState {
    pub promises: BTreeMap<PromiseId, Promise>,
    /// The terminal promises in `promises`, oldest settled first. Pruning follows this
    /// order and not the ids, so a promise that was pending for a long time can still
    /// be awaited once it has settled.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub settled: Vec<PromiseId>,
}

/// Terminal promises state keeps, the most recently settled ones. An older id reads as
/// unknown, which `await` reports and a late resolution ignores.
pub const MAX_RETAINED_TERMINAL_PROMISES: usize = 256;

impl PromiseComponentState {
    pub fn pending(&self) -> impl Iterator<Item = &Promise> {
        self.promises
            .values()
            .filter(|promise| promise.status == PromiseStatus::Pending)
    }

    pub fn pending_for_run(&self, run_id: RunId) -> impl Iterator<Item = &Promise> {
        self.pending()
            .filter(move |promise| promise.scope == PromiseScope::Run { run_id })
    }

    /// Detached work the session still waits for. Quiet promises are not part of it.
    pub fn pending_followups(&self) -> impl Iterator<Item = &Promise> {
        self.pending()
            .filter(|promise| promise.scope == PromiseScope::Session && promise.notify)
    }
}

/// How a promise reached a terminal state. Used by `ResolvePromise`
/// admission; all transports (push notifications, poll results, timers,
/// cancellation) converge on this one funnel.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
#[cfg_attr(feature = "contract", derive(schemars::JsonSchema))]
pub enum PromiseResolution {
    Resolved {
        payload_ref: Option<BlobRef>,
        /// How the work ended, in a few words that follow its name, such as "finished
        /// with exit code 1".
        #[serde(default, skip_serializing_if = "Option::is_none")]
        summary: Option<String>,
    },
    Failed {
        error_ref: Option<BlobRef>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        summary: Option<String>,
    },
    Cancelled,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Event {
    Created {
        promise: Promise,
    },
    Resolved {
        promise_id: PromiseId,
        payload_ref: Option<BlobRef>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        summary: Option<String>,
    },
    Failed {
        promise_id: PromiseId,
        error_ref: Option<BlobRef>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        summary: Option<String>,
    },
    Cancelled {
        promise_id: PromiseId,
    },
    Detached {
        promise_id: PromiseId,
        /// Whether settling starts a follow-up run.
        #[serde(default = "notifies_by_default", skip_serializing_if = "is_true")]
        notify: bool,
    },
    /// The model got these results, or was told that they are there.
    Delivered {
        promise_ids: Vec<PromiseId>,
    },
}

pub type PromiseEvent = Event;

pub(crate) fn apply_event(state: &mut CoreAgentState, event: &Event) -> Result<(), DomainError> {
    match event {
        Event::Created { promise } => {
            if promise.status != PromiseStatus::Pending {
                return Err(DomainError::InvariantViolation(
                    "promises are created pending".into(),
                ));
            }
            if state.promises.promises.contains_key(&promise.promise_id) {
                return Err(DomainError::InvariantViolation(format!(
                    "duplicate promise id {}",
                    promise.promise_id
                )));
            }
            if let PromiseScope::Run { run_id } = promise.scope {
                let owned_by_active = state
                    .runs
                    .active
                    .as_ref()
                    .is_some_and(|active| active.run_id == run_id);
                if !owned_by_active {
                    return Err(DomainError::InvariantViolation(format!(
                        "promise {} is scoped to run {} which is not active",
                        promise.promise_id, run_id
                    )));
                }
            }
            state.id_cursors.last_promise_id = state
                .id_cursors
                .last_promise_id
                .max(promise.promise_id.number());
            state
                .promises
                .promises
                .insert(promise.promise_id.clone(), promise.clone());
            Ok(())
        }
        Event::Resolved {
            promise_id,
            payload_ref,
            summary,
        } => {
            let promise = pending_promise_mut(state, promise_id)?;
            promise.status = PromiseStatus::Resolved;
            promise.payload_ref = payload_ref.clone();
            promise.summary = summary.clone();
            state.promises.settled.push(promise_id.clone());
            Ok(())
        }
        Event::Failed {
            promise_id,
            error_ref,
            summary,
        } => {
            let promise = pending_promise_mut(state, promise_id)?;
            promise.status = PromiseStatus::Failed;
            promise.error_ref = error_ref.clone();
            promise.summary = summary.clone();
            state.promises.settled.push(promise_id.clone());
            Ok(())
        }
        Event::Cancelled { promise_id } => {
            let promise = pending_promise_mut(state, promise_id)?;
            promise.status = PromiseStatus::Cancelled;
            state.promises.settled.push(promise_id.clone());
            Ok(())
        }
        Event::Detached { promise_id, notify } => {
            let promise = pending_promise_mut(state, promise_id)?;
            promise.scope = PromiseScope::Session;
            promise.notify = *notify;
            Ok(())
        }
        Event::Delivered { promise_ids } => {
            for promise_id in promise_ids {
                // A promise can leave state between the note about it and this fact.
                if let Some(promise) = state.promises.promises.get_mut(promise_id) {
                    promise.delivered = true;
                }
            }
            Ok(())
        }
    }
}

/// Only ever runs with no batch open, so nothing a batch waits on can go. Pending
/// promises always stay, and the id cursor is unaffected.
pub(crate) fn prune_terminal_promises(state: &mut CoreAgentState) {
    let PromiseComponentState { promises, settled } = &mut state.promises;
    let excess = settled.len().saturating_sub(MAX_RETAINED_TERMINAL_PROMISES);
    for promise_id in settled.drain(..excess) {
        promises.remove(&promise_id);
    }
}

/// A resolution or cancel can name a promise state has since pruned. Ids are never
/// reused, so an id the cursor has passed is that case and not a mistake.
pub(crate) fn promise_was_pruned(state: &CoreAgentState, promise_id: &PromiseId) -> bool {
    promise_id.number() <= state.id_cursors.last_promise_id
        && !state.promises.promises.contains_key(promise_id)
}

/// What one terminal joined promise means for the call parked on it, for the
/// model batch and for a code tool call alike.
pub(crate) struct JoinedCallOutcome {
    pub status: crate::ToolCallStatus,
    pub output_ref: Option<BlobRef>,
    pub error_ref: Option<BlobRef>,
    /// What the model reads as the tool result.
    pub content_ref: BlobRef,
}

/// `None` for a promise still pending that nothing is cancelling. With
/// `cancel_pending` the holder is ending the wait itself, so a cancelled promise
/// says nothing about its receiver.
pub(crate) fn joined_call_outcome(
    promise: &Promise,
    cancel_pending: bool,
) -> Option<JoinedCallOutcome> {
    use crate::ToolCallStatus;
    let failed = |status, error_ref: BlobRef| JoinedCallOutcome {
        status,
        output_ref: None,
        error_ref: Some(error_ref.clone()),
        content_ref: error_ref,
    };
    Some(match promise.status {
        PromiseStatus::Resolved => JoinedCallOutcome {
            status: ToolCallStatus::Succeeded,
            output_ref: promise.payload_ref.clone(),
            error_ref: None,
            content_ref: promise
                .payload_ref
                .clone()
                .unwrap_or_else(crate::empty_success_ref),
        },
        PromiseStatus::Failed => failed(
            ToolCallStatus::Failed,
            promise
                .error_ref
                .clone()
                .unwrap_or_else(crate::failed_without_detail_ref),
        ),
        PromiseStatus::Cancelled if !cancel_pending => {
            failed(ToolCallStatus::Cancelled, crate::receiver_cancelled_ref())
        }
        PromiseStatus::Cancelled | PromiseStatus::Pending if cancel_pending => failed(
            ToolCallStatus::Cancelled,
            crate::cancelled_tool_result_ref(),
        ),
        PromiseStatus::Cancelled | PromiseStatus::Pending => return None,
    })
}

fn pending_promise_mut<'state>(
    state: &'state mut CoreAgentState,
    promise_id: &PromiseId,
) -> Result<&'state mut Promise, DomainError> {
    let promise = state.promises.promises.get_mut(promise_id).ok_or_else(|| {
        DomainError::InvariantViolation(format!("unknown promise {}", promise_id))
    })?;
    if promise.status.is_terminal() {
        return Err(DomainError::InvariantViolation(format!(
            "promise {} is already terminal",
            promise_id
        )));
    }
    Ok(promise)
}

/// Tool effect vocabulary: tool executions create promises by attaching a
/// `lightspeed.core.promise.create` effect to their call result. The drive
/// turns each effect into an explicit `Promise(Created)` event in the same
/// append as the call completion, so promise creation is log-backed and
/// replay-deterministic.
pub const PROMISE_CREATE_EFFECT_KIND: &str = "lightspeed.core.promise.create";
pub const PROMISE_CANCEL_EFFECT_KIND: &str = "lightspeed.core.promise.cancel";
pub const PROMISE_DETACH_EFFECT_KIND: &str = "lightspeed.core.promise.detach";
pub const PROMISE_SETTLE_EFFECT_KIND: &str = "lightspeed.core.promise.settle";

pub const PROMISE_EFFECT_ID: &str = "promise_id";
pub const PROMISE_EFFECT_SOURCE: &str = "source";
pub const PROMISE_EFFECT_FIRE_AT_MS: &str = "fire_at_ms";
pub const PROMISE_EFFECT_DEADLINE_AT_MS: &str = "deadline_at_ms";
pub const PROMISE_EFFECT_SOURCE_TIMER: &str = "timer";
pub const PROMISE_EFFECT_SOURCE_WORKFLOW: &str = "workflow";
pub const PROMISE_EFFECT_PRODUCER_WORKFLOW_ID: &str = "producer_workflow_id";
pub const PROMISE_EFFECT_PRODUCER_WORKFLOW_KIND: &str = "producer_workflow_kind";
pub const PROMISE_EFFECT_INVOCATION_ID: &str = "invocation_id";
pub const PROMISE_EFFECT_COMPLETION_KEY: &str = "completion_key";
pub const PROMISE_EFFECT_SOURCE_PROCESS: &str = "process";
pub const PROMISE_EFFECT_ENVIRONMENT_ID: &str = "environment_id";
pub const PROMISE_EFFECT_PROCESS_ID: &str = "process_id";
pub const PROMISE_EFFECT_COMMAND: &str = "command";
pub const PROMISE_EFFECT_NOTIFY: &str = "notify";
pub const PROMISE_EFFECT_SUMMARY: &str = "summary";
pub const PROMISE_EFFECT_PAYLOAD: &str = "payload";

/// Build the creation effect a tool executor attaches to its call result.
pub fn promise_create_effect(
    promise_id: &PromiseId,
    source: &PromiseSource,
    deadline_at_ms: Option<u64>,
) -> crate::ToolEffect {
    let mut data = BTreeMap::new();
    data.insert(PROMISE_EFFECT_ID.to_owned(), promise_id.as_str().to_owned());
    match source {
        PromiseSource::Timer { fire_at_ms } => {
            data.insert(
                PROMISE_EFFECT_SOURCE.to_owned(),
                PROMISE_EFFECT_SOURCE_TIMER.to_owned(),
            );
            data.insert(PROMISE_EFFECT_FIRE_AT_MS.to_owned(), fire_at_ms.to_string());
        }
        PromiseSource::Workflow {
            producer_workflow_id,
            producer_workflow_kind,
            invocation_id,
            completion_key,
        } => {
            data.insert(
                PROMISE_EFFECT_SOURCE.to_owned(),
                PROMISE_EFFECT_SOURCE_WORKFLOW.to_owned(),
            );
            data.insert(
                PROMISE_EFFECT_PRODUCER_WORKFLOW_ID.to_owned(),
                producer_workflow_id.clone(),
            );
            data.insert(
                PROMISE_EFFECT_PRODUCER_WORKFLOW_KIND.to_owned(),
                producer_workflow_kind.clone(),
            );
            data.insert(
                PROMISE_EFFECT_INVOCATION_ID.to_owned(),
                invocation_id.clone(),
            );
            data.insert(
                PROMISE_EFFECT_COMPLETION_KEY.to_owned(),
                completion_key.clone(),
            );
        }
        PromiseSource::Process {
            environment_id,
            process_id,
            command,
        } => {
            for (key, value) in [
                (PROMISE_EFFECT_SOURCE, PROMISE_EFFECT_SOURCE_PROCESS),
                (PROMISE_EFFECT_ENVIRONMENT_ID, environment_id.as_str()),
                (PROMISE_EFFECT_PROCESS_ID, process_id),
                (PROMISE_EFFECT_COMMAND, command),
            ] {
                data.insert(key.to_owned(), value.to_owned());
            }
        }
    }
    if let Some(deadline_at_ms) = deadline_at_ms {
        data.insert(
            PROMISE_EFFECT_DEADLINE_AT_MS.to_owned(),
            deadline_at_ms.to_string(),
        );
    }
    crate::ToolEffect {
        kind: PROMISE_CREATE_EFFECT_KIND.to_owned(),
        data,
        refs: BTreeMap::new(),
    }
}

/// Build the effect a revocation tool attaches after it has best-effort
/// cancelled the native source. The drive turns this into
/// `Promise(Cancelled)` in the same append as the tool call completion.
pub fn promise_cancel_effect(promise_id: &PromiseId) -> crate::ToolEffect {
    let mut data = BTreeMap::new();
    data.insert(PROMISE_EFFECT_ID.to_owned(), promise_id.as_str().to_owned());
    crate::ToolEffect {
        kind: PROMISE_CANCEL_EFFECT_KIND.to_owned(),
        data,
        refs: BTreeMap::new(),
    }
}

/// Build the effect a detach tool attaches after validating ownership. The
/// drive turns this into `Promise(Detached)` in the same append as the tool
/// call completion.
pub fn promise_detach_effect(promise_id: &PromiseId, notify: bool) -> crate::ToolEffect {
    let mut data = BTreeMap::new();
    data.insert(PROMISE_EFFECT_ID.to_owned(), promise_id.as_str().to_owned());
    if !notify {
        data.insert(PROMISE_EFFECT_NOTIFY.to_owned(), false.to_string());
    }
    crate::ToolEffect {
        kind: PROMISE_DETACH_EFFECT_KIND.to_owned(),
        data,
        refs: BTreeMap::new(),
    }
}

/// Build the effect of a call that saw the end of a running command itself, by
/// reading or stopping it. Its result shows the model that end, so the promise
/// settles as delivered and nobody is told a second time.
pub fn promise_settle_effect(
    promise_id: &PromiseId,
    payload_ref: BlobRef,
    summary: String,
) -> crate::ToolEffect {
    crate::ToolEffect {
        kind: PROMISE_SETTLE_EFFECT_KIND.to_owned(),
        data: BTreeMap::from([
            (PROMISE_EFFECT_ID.to_owned(), promise_id.as_str().to_owned()),
            (PROMISE_EFFECT_SUMMARY.to_owned(), summary),
        ]),
        refs: BTreeMap::from([(PROMISE_EFFECT_PAYLOAD.to_owned(), payload_ref)]),
    }
}

/// Decode a creation effect back into a pending promise owned by `run_id`.
/// Returns `None` for effects of other kinds; malformed promise effects are
/// invariant violations (they came from our own executors).
pub(crate) fn promise_from_create_effect(
    effect: &crate::ToolEffect,
    run_id: RunId,
) -> Result<Option<Promise>, DomainError> {
    if effect.kind != PROMISE_CREATE_EFFECT_KIND {
        return Ok(None);
    }
    let field = |key: &str| {
        effect.data.get(key).cloned().ok_or_else(|| {
            DomainError::InvariantViolation(format!("promise create effect is missing `{key}`"))
        })
    };
    let promise_id = PromiseId::try_new(field(PROMISE_EFFECT_ID)?).map_err(|error| {
        DomainError::InvariantViolation(format!("promise create effect has an invalid id: {error}"))
    })?;
    let source_kind = field(PROMISE_EFFECT_SOURCE)?;
    let parse_u64 = |key: &str, value: String| {
        value.parse::<u64>().map_err(|_| {
            DomainError::InvariantViolation(format!("promise create effect `{key}` is not a u64"))
        })
    };
    let source = match source_kind.as_str() {
        PROMISE_EFFECT_SOURCE_TIMER => PromiseSource::Timer {
            fire_at_ms: parse_u64(PROMISE_EFFECT_FIRE_AT_MS, field(PROMISE_EFFECT_FIRE_AT_MS)?)?,
        },
        PROMISE_EFFECT_SOURCE_WORKFLOW => {
            // Workflow-source promises are created only through the trusted
            // workflow-tool invocation effect, which validates them against
            // the durable binding; a generic promise-create effect must not
            // mint one.
            return Err(DomainError::InvariantViolation(
                "workflow-source promises are created by workflow-tool invocation effects, not generic promise-create effects"
                    .to_owned(),
            ));
        }
        PROMISE_EFFECT_SOURCE_PROCESS => PromiseSource::Process {
            environment_id: EnvironmentId::try_new(field(PROMISE_EFFECT_ENVIRONMENT_ID)?).map_err(
                |error| {
                    DomainError::InvariantViolation(format!(
                        "promise create effect has an invalid environment id: {error}"
                    ))
                },
            )?,
            process_id: field(PROMISE_EFFECT_PROCESS_ID)?,
            command: field(PROMISE_EFFECT_COMMAND)?,
        },
        other => {
            return Err(DomainError::InvariantViolation(format!(
                "unknown promise source kind `{other}`"
            )));
        }
    };
    let deadline_at_ms = effect
        .data
        .get(PROMISE_EFFECT_DEADLINE_AT_MS)
        .map(|value| parse_u64(PROMISE_EFFECT_DEADLINE_AT_MS, value.clone()))
        .transpose()?;
    Ok(Some(Promise {
        promise_id,
        source,
        scope: PromiseScope::Run { run_id },
        ownership: PromiseOwnership::Model,
        status: PromiseStatus::Pending,
        payload_ref: None,
        error_ref: None,
        deadline_at_ms,
        notify: true,
        summary: None,
        delivered: false,
    }))
}

/// The promise an effect of `kind` names; `None` for effects of other kinds.
fn promise_id_from_effect(
    effect: &crate::ToolEffect,
    kind: &str,
) -> Result<Option<PromiseId>, DomainError> {
    if effect.kind != kind {
        return Ok(None);
    }
    let promise_id = effect.data.get(PROMISE_EFFECT_ID).ok_or_else(|| {
        DomainError::InvariantViolation(format!("effect {kind} is missing `promise_id`"))
    })?;
    PromiseId::try_new(promise_id.clone())
        .map(Some)
        .map_err(|error| {
            DomainError::InvariantViolation(format!("effect {kind} has an invalid id: {error}"))
        })
}

pub(crate) fn promise_id_from_cancel_effect(
    effect: &crate::ToolEffect,
) -> Result<Option<PromiseId>, DomainError> {
    promise_id_from_effect(effect, PROMISE_CANCEL_EFFECT_KIND)
}

/// The promise to detach, and whether it starts a follow-up run once it settles.
pub(crate) fn detach_from_effect(
    effect: &crate::ToolEffect,
) -> Result<Option<(PromiseId, bool)>, DomainError> {
    let notify = effect
        .data
        .get(PROMISE_EFFECT_NOTIFY)
        .is_none_or(|notify| notify != "false");
    Ok(promise_id_from_effect(effect, PROMISE_DETACH_EFFECT_KIND)?.map(|id| (id, notify)))
}

/// A settlement the call's own result already shows to the model.
pub(crate) struct ObservedSettlement {
    pub promise_id: PromiseId,
    pub payload_ref: BlobRef,
    pub summary: Option<String>,
}

pub(crate) fn settlement_from_effect(
    effect: &crate::ToolEffect,
) -> Result<Option<ObservedSettlement>, DomainError> {
    let Some(promise_id) = promise_id_from_effect(effect, PROMISE_SETTLE_EFFECT_KIND)? else {
        return Ok(None);
    };
    let payload_ref = effect
        .refs
        .get(PROMISE_EFFECT_PAYLOAD)
        .cloned()
        .ok_or_else(|| {
            DomainError::InvariantViolation("promise settle effect is missing its payload".into())
        })?;
    Ok(Some(ObservedSettlement {
        promise_id,
        payload_ref,
        summary: effect.data.get(PROMISE_EFFECT_SUMMARY).cloned(),
    }))
}

#[cfg(test)]
mod id_tests {
    use super::*;

    #[test]
    fn promise_ids_are_canonical_counters() {
        assert_eq!(PromiseId::from_number(7).as_str(), "promise_7");
        assert_eq!(PromiseId::from_number(0).number(), 0);
        assert_eq!(
            PromiseId::try_new("promise_12")
                .expect("canonical")
                .number(),
            12
        );
        for malformed in [
            "",
            "promise_",
            "promise_07",
            "promise_a",
            "promise-7",
            "7",
            "wtp:sha256:abc",
            "promise_7 ",
            "promise_123456789012345678901",
        ] {
            assert!(PromiseId::try_new(malformed).is_err(), "{malformed:?}");
        }
    }

    #[test]
    fn promise_ids_order_numerically_and_round_trip_as_strings() {
        assert!(PromiseId::from_number(9) < PromiseId::from_number(10));
        let encoded = serde_json::to_string(&PromiseId::from_number(10)).expect("encode");
        assert_eq!(encoded, "\"promise_10\"");
        let decoded: PromiseId = serde_json::from_str(&encoded).expect("decode");
        assert_eq!(decoded, PromiseId::from_number(10));
        assert!(serde_json::from_str::<PromiseId>("\"promise_x\"").is_err());
    }

    #[test]
    fn allocator_counts_up_from_the_base() {
        let allocator = PromiseIdAllocator::new(4);
        assert_eq!(allocator.allocate(), PromiseId::from_number(4));
        assert_eq!(allocator.allocate(), PromiseId::from_number(5));
    }
}
