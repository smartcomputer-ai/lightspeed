//! The journal pump. One activity reads an agent instance's journal through
//! one envd connection, folds conversation frames into transcript items, and
//! commits each page in one store transaction: open-item content, preview
//! blocks, completed items, the fold checkpoint and the journal cursor. It
//! returns to the controller only at a control frame, the instance's end,
//! cancellation or its wait budget.
//!
//! A page is acknowledged to envd only after it committed. The commit that
//! ends at a control frame also stores that frame's driver transition, so a
//! pump whose result is lost hands the same stop to its retry, or to the
//! controller's position read, from the store.
mod blocks;

use super::{ActivityState, activity_error, client, invalid, session_store_failure};
use acp::{AcpDriver, AcpFact, Content, FoldStep, TranscriptFold, TranscriptOp};
use environment_client::{ClientError, DataClient};
use environment_protocol::{
    data::server::{ReadServerParams, ReadServerResponse, ServerInstanceState, ServerJournalEntry},
    ids::ServerInstanceId,
};
use harness::{
    BlobRef, SessionId, SessionPosition,
    external::{ExternalEvent, ExternalTranscriptItem as Item},
    storage::{
        BlobStore, DraftBlock, DraftMutation, ExternalImportCommit, SessionDraftStore,
        SessionStoreError,
    },
};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, time::Duration};
use temporal_workflow::{
    ExternalControl, ExternalPositionRequest, ExternalPumpRequest, ExternalPumpResult,
    ExternalPumpStop, ExternalSealRequest, ExternalSealResult,
};
use temporalio_common::error::ApplicationFailure;
use temporalio_sdk::activities::{ActivityContext, ActivityError};
use tokio::time::Instant;

/// Journal entries committed together at most.
const PAGE_ENTRIES: u32 = 64;
/// After the first frame of a batch, how long the pump keeps reading before
/// it commits. Control frames end a batch at once.
const BATCH_WINDOW: Duration = Duration::from_millis(250);
/// A read that outlives its own wait by this much is abandoned.
const READ_GRACE: Duration = Duration::from_secs(5);
/// Largest driver transition a stop may carry into workflow history.
const MAX_CONTROL_BYTES: usize = 256 * 1024;

/// The importer's checkpoint, stored with the import state.
#[derive(Default, Serialize, Deserialize)]
struct Checkpoint {
    run_id: Option<u64>,
    fold: TranscriptFold,
    output: Option<BlobRef>,
    /// The stop of the commit that wrote this checkpoint.
    #[serde(skip_serializing_if = "Option::is_none")]
    stop: Option<ExternalPumpStop>,
}

fn checkpoint(state: serde_json::Value) -> Result<Checkpoint, ActivityError> {
    if state.is_null() {
        Ok(Checkpoint::default())
    } else {
        serde_json::from_value(state).map_err(invalid)
    }
}

/// A store refusal is not the environment's fault; the controller fails on it
/// instead of fencing the agent process. Store outages stay retryable.
fn import_store_failure(error: SessionStoreError) -> ActivityError {
    match error {
        SessionStoreError::Store { .. } => activity_error(error),
        error => ActivityError::from(
            ApplicationFailure::builder(error)
                .type_name(temporal_workflow::EXTERNAL_IMPORT_STORE_REJECTED_ERROR_TYPE.to_owned())
                .non_retryable(true)
                .build(),
        ),
    }
}

/// A pump commit the store refused. Temporal can run an attempt that missed
/// its heartbeat alongside its retry; when the other attempt committed
/// first, the stored cursor moved past the one this attempt started from,
/// and a retry continues from what that attempt committed. Any other refusal
/// is the store's, as [`import_store_failure`] says.
async fn pump_commit_failure(
    drafts: &dyn SessionDraftStore,
    session_id: &SessionId,
    instance_id: &str,
    attempt_cursor: u64,
    error: SessionStoreError,
) -> ActivityError {
    if matches!(error, SessionStoreError::Store { .. }) {
        return import_store_failure(error);
    }
    match drafts.external_import_state(session_id, instance_id).await {
        Ok(stored) if stored.cursor != attempt_cursor => activity_error(format!(
            "another attempt of this journal pump committed first: {error}"
        )),
        _ => import_store_failure(error),
    }
}

// A page that fails sequence or message validation cannot be safely imported.
// Reconnect transient transports, but expose a malformed page to the controller.
fn journal_error(error: ClientError) -> ActivityError {
    match error {
        ClientError::Decode(_) | ClientError::InvalidMessage(_) => invalid(error),
        other => super::client_activity_error(other),
    }
}

fn drafts(state: &ActivityState) -> Result<&dyn SessionDraftStore, ActivityError> {
    state
        .storage()
        .drafts
        .as_deref()
        .ok_or_else(|| invalid("external transcript store unavailable"))
}

/// One storage step of a page, in journal order.
#[derive(Debug, PartialEq, Eq)]
enum Step {
    Observe {
        seq: u64,
        data: Vec<u8>,
        received_ms: u64,
    },
    /// The journal lost entries: commit every open item as it stands.
    SealAll,
    /// The agent confirmed steered input. Some adapters never echo the user
    /// message, so the confirmation separates assistant messages.
    SealText,
}

/// What journal pages mean, before any storage.
#[derive(Debug, Default)]
struct Batch {
    through: u64,
    entries: u32,
    steps: Vec<Step>,
    gaps: Vec<ExternalEvent>,
    stop: Option<ExternalPumpStop>,
}

/// Interprets journal frames. A drain carries no driver and interprets no
/// control frames.
struct Reader {
    driver: Option<AcpDriver>,
    /// Conversation content is imported into this run.
    run_id: Option<u64>,
    replaying: bool,
    instance_id: String,
}

impl Reader {
    fn imports(&self) -> bool {
        self.run_id.is_some() && !self.replaying
    }

    fn lost(batch: &mut Batch, reason: String) {
        batch.stop = Some(ExternalPumpStop {
            lost: Some(reason),
            ..ExternalPumpStop::default()
        });
    }

    /// Read one page into the batch. Stops at the first control frame, gap
    /// or unreadable frame; the suffix stays at envd for the next pump.
    fn read(&mut self, page: ReadServerResponse, batch: &mut Batch) -> Result<(), ActivityError> {
        let imports = self.imports();
        for entry in page.entries {
            batch.entries += 1;
            match entry {
                ServerJournalEntry::Gap { from, through, .. } => {
                    if imports {
                        batch.steps.push(Step::SealAll);
                    }
                    batch.gaps.push(ExternalEvent::Gap {
                        run_id: self.run_id,
                        instance_id: self.instance_id.clone(),
                        from,
                        through,
                    });
                    batch.through = through;
                    Self::lost(batch, "external agent journal has a gap".into());
                    return Ok(());
                }
                ServerJournalEntry::Message {
                    seq,
                    data,
                    received_ms,
                } => {
                    batch.through = seq;
                    let Some(driver) = self.driver.as_mut() else {
                        if imports {
                            batch.steps.push(Step::Observe {
                                seq,
                                data: data.as_bytes().to_vec(),
                                received_ms,
                            });
                        }
                        continue;
                    };
                    let mut next = driver.clone();
                    let transition = match next.receive(data.as_bytes()) {
                        Ok(transition) => transition,
                        Err(error) => {
                            Self::lost(batch, error.to_string());
                            return Ok(());
                        }
                    };
                    let replay = transition
                        .facts
                        .iter()
                        .any(|f| matches!(f, AcpFact::Update { replay: true }));
                    let facts: Vec<_> = transition
                        .facts
                        .into_iter()
                        .filter(|f| !matches!(f, AcpFact::Update { .. }))
                        .collect();
                    let control =
                        next != *driver || !facts.is_empty() || !transition.commands.is_empty();
                    // The native frame can be several MiB. Only bounded control
                    // metadata may enter Temporal history or its continuation.
                    if control
                        && serde_json::to_vec(&(&next, &facts, &transition.commands))
                            .map_err(invalid)?
                            .len()
                            > MAX_CONTROL_BYTES
                    {
                        Self::lost(
                            batch,
                            "external agent control metadata exceeds 256 KiB".into(),
                        );
                        return Ok(());
                    }
                    if imports && !replay {
                        batch.steps.push(Step::Observe {
                            seq,
                            data: data.as_bytes().to_vec(),
                            received_ms,
                        });
                    }
                    if control {
                        if imports
                            && facts
                                .iter()
                                .any(|f| matches!(f, AcpFact::SteeringAccepted { .. }))
                        {
                            batch.steps.push(Step::SealText);
                        }
                        *driver = next.clone();
                        batch.stop = Some(ExternalPumpStop {
                            control: Some(ExternalControl {
                                driver: next,
                                facts,
                                commands: transition.commands,
                            }),
                            ..ExternalPumpStop::default()
                        });
                        return Ok(());
                    }
                }
            }
        }
        if batch.through == page.end
            && !matches!(
                page.state,
                ServerInstanceState::Running {}
                    | ServerInstanceState::Starting {}
                    | ServerInstanceState::Stopping {}
            )
        {
            batch.stop = Some(ExternalPumpStop {
                lost: Some(format!("external agent ended: {:?}", page.state)),
                settled: true,
                control: None,
            });
        }
        Ok(())
    }
}

/// The open items of one instance's run and the pending page.
struct Import<'a> {
    session_id: &'a SessionId,
    instance_id: &'a str,
    drafts: &'a dyn SessionDraftStore,
    blobs: &'a dyn BlobStore,
    state: Checkpoint,
    /// Committed through, and the session head after that commit.
    cursor: u64,
    head: Option<SessionPosition>,
    observed_at_ms: u64,
    blocks: BTreeMap<String, DraftBlock>,
    mutations: Vec<DraftMutation>,
    events: Vec<ExternalEvent>,
}

impl Import<'_> {
    /// Items are imported into `run_id` from here on.
    fn begin_run(&mut self, run_id: u64) -> Result<(), ActivityError> {
        if self.state.run_id != Some(run_id) {
            if !self.state.fold.is_empty() {
                return Err(invalid(
                    "external run changed while transcript items were open",
                ));
            }
            self.state = Checkpoint {
                run_id: Some(run_id),
                ..Checkpoint::default()
            };
        }
        Ok(())
    }

    async fn execute(&mut self, steps: Vec<Step>) -> Result<(), ActivityError> {
        for step in steps {
            match step {
                Step::Observe {
                    seq,
                    data,
                    received_ms,
                } => {
                    let step =
                        self.state
                            .fold
                            .observe(self.instance_id, seq, &data, Some(received_ms));
                    self.run(step).await?;
                }
                Step::SealAll => {
                    let step = self.state.fold.seal_all();
                    self.run(step).await?;
                }
                Step::SealText => {
                    let ops = self.state.fold.seal_text();
                    self.apply(ops).await?;
                }
            }
        }
        Ok(())
    }

    /// Execute one fold step, supplying each tool step with its stored snapshot.
    async fn run(&mut self, step: FoldStep) -> Result<(), ActivityError> {
        self.apply(step.ops).await?;
        for tool in step.tools {
            let (snapshot_id, size) = tool.snapshot();
            let snapshot = self.take_bytes(&snapshot_id, size).await?;
            let ops = self
                .state
                .fold
                .resume_tool(tool, &snapshot)
                .map_err(invalid)?;
            self.apply(ops).await?;
        }
        Ok(())
    }

    async fn apply(&mut self, ops: Vec<TranscriptOp>) -> Result<(), ActivityError> {
        for op in ops {
            match op {
                TranscriptOp::Append {
                    item_id,
                    kind,
                    offset,
                    text,
                } => self.put_block(item_id, kind, offset, &text),
                TranscriptOp::Retire { item_id, size } => self.retire(&item_id, size),
                TranscriptOp::Commit {
                    mut item,
                    text,
                    native,
                    output,
                } => {
                    item.text_ref = self.publish(text).await?;
                    item.native_ref = self.publish(native).await?;
                    if output {
                        self.state.output = item.text_ref.clone();
                    }
                    self.emit(*item);
                }
                TranscriptOp::ClearOutput => self.state.output = None,
            }
        }
        Ok(())
    }

    async fn publish(&mut self, content: Content) -> Result<Option<BlobRef>, ActivityError> {
        match content {
            Content::None => Ok(None),
            Content::Draft { item_id, size } => self.seal_text_blob(&item_id, size).await,
            Content::Bytes(bytes) => Ok(Some(
                self.blobs.put_bytes(bytes).await.map_err(activity_error)?,
            )),
        }
    }

    fn emit(&mut self, item: Item) {
        if let Some(run_id) = self.state.run_id {
            self.events.push(ExternalEvent::TranscriptItemCommitted {
                run_id,
                instance_id: self.instance_id.to_owned(),
                item,
            });
        }
    }

    fn pending(&self) -> bool {
        !self.blocks.is_empty() || !self.mutations.is_empty() || !self.events.is_empty()
    }

    /// Commit the pending page through `through` in one transaction.
    async fn commit(
        &mut self,
        through: u64,
        sealed: bool,
        stop: Option<ExternalPumpStop>,
    ) -> Result<(), SessionStoreError> {
        self.state.stop = stop;
        let events = std::mem::take(&mut self.events)
            .iter()
            .map(|e| e.uncommitted(self.observed_at_ms))
            .collect::<Result<_, _>>()
            .map_err(|error| SessionStoreError::DataRejected {
                message: error.to_string(),
            })?;
        let mut mutations = std::mem::take(&mut self.mutations);
        mutations.extend(
            std::mem::take(&mut self.blocks)
                .into_values()
                .map(DraftMutation::Append),
        );
        let state =
            serde_json::to_value(&self.state).map_err(|error| SessionStoreError::DataRejected {
                message: error.to_string(),
            })?;
        self.head = self
            .drafts
            .commit_external_import(
                self.session_id,
                ExternalImportCommit {
                    run_id: self.state.run_id,
                    instance_id: self.instance_id.to_owned(),
                    expected_cursor: self.cursor,
                    through,
                    sealed,
                    expected_head: self.head.clone(),
                    mutations,
                    state,
                    events,
                },
            )
            .await?;
        self.cursor = through;
        Ok(())
    }

    fn result(&self, stop: Option<ExternalPumpStop>) -> ExternalPumpResult {
        ExternalPumpResult {
            cursor: self.cursor,
            head: self.head.clone(),
            stop: stop.unwrap_or_default(),
        }
    }
}

/// Heartbeat for as long as the pump runs, so the controller's cancellation
/// reaches it and a lost worker is noticed.
async fn keep_alive(ctx: &ActivityContext) {
    let mut ticker =
        tokio::time::interval(temporal_workflow::ACTIVITY_CANCELLATION_HEARTBEAT_INTERVAL);
    loop {
        ticker.tick().await;
        ctx.record_heartbeat(())
            .await
            .expect("unit heartbeat serializes");
    }
}

pub(in crate::worker::activities) async fn pump(
    ctx: &ActivityContext,
    state: &ActivityState,
    request: ExternalPumpRequest,
) -> Result<ExternalPumpResult, ActivityError> {
    let work = pump_journal(ctx, state, request);
    let heartbeat = keep_alive(ctx);
    tokio::pin!(work, heartbeat);
    tokio::select! {
        result = &mut work => result,
        _ = &mut heartbeat => unreachable!("heartbeat ticker never completes"),
    }
}

/// One journal read, abandoned on cancellation or when it outlives its wait.
/// Either way the pump returns what it committed.
async fn read(
    ctx: &ActivityContext,
    client: &DataClient,
    params: &ReadServerParams,
) -> Result<Option<ReadServerResponse>, ActivityError> {
    let budget = Duration::from_millis(params.wait_ms) + READ_GRACE;
    tokio::select! {
        biased;
        _ = ctx.cancelled() => Ok(None),
        page = tokio::time::timeout(budget, client.read_server(params)) => match page {
            Ok(page) => page.map(Some).map_err(journal_error),
            Err(_) => Ok(None),
        },
    }
}

async fn pump_journal(
    ctx: &ActivityContext,
    state: &ActivityState,
    request: ExternalPumpRequest,
) -> Result<ExternalPumpResult, ActivityError> {
    let storage = state.storage();
    let drafts = drafts(state)?;
    let stored = drafts
        .external_import_state(&request.session_id, &request.instance_id)
        .await
        .map_err(import_store_failure)?;
    let mut saved = checkpoint(stored.state)?;
    // A store ahead of the controller holds what an earlier attempt of this
    // pump committed before its result was lost, or the controller forgot the
    // cursor of a process it gave up on. The controller does not append while
    // a pump runs, so the session's current head is the one to commit at.
    let (cursor, head) = match stored.cursor.cmp(&request.cursor) {
        std::cmp::Ordering::Less => {
            return Err(invalid("external import is behind its controller"));
        }
        std::cmp::Ordering::Equal => (request.cursor, request.expected_head.clone()),
        std::cmp::Ordering::Greater => {
            let head = storage
                .sessions
                .head(&request.session_id)
                .await
                .map_err(import_store_failure)?;
            if request.driver.is_some()
                && let Some(stop) = saved.stop.take()
            {
                return Ok(ExternalPumpResult {
                    cursor: stored.cursor,
                    head,
                    stop,
                });
            }
            (stored.cursor, head)
        }
    };
    let mut import = Import {
        session_id: &request.session_id,
        instance_id: &request.instance_id,
        drafts,
        blobs: storage.blobs.as_ref(),
        state: saved,
        cursor,
        head,
        observed_at_ms: request.observed_at_ms,
        blocks: BTreeMap::new(),
        mutations: vec![],
        events: vec![],
    };
    if let Some(run_id) = request.run_id {
        import.begin_run(run_id)?;
    }
    let mut reader = Reader {
        driver: request.driver.clone(),
        run_id: request.run_id,
        replaying: request.replaying,
        instance_id: request.instance_id.clone(),
    };
    let client = client(state, &request.environment_id).await?;
    let limits = &client.initialize_response().limits;
    let ceiling = limits
        .server
        .as_ref()
        .ok_or_else(|| invalid(anyhow::anyhow!("agent capabilities unavailable")))?;
    let page_entries = ceiling.max_read_entries.min(PAGE_ENTRIES);
    let max_wait = limits.max_wait_ms;
    let instance_id = ServerInstanceId::new(&request.instance_id).map_err(invalid)?;
    let deadline = Instant::now() + Duration::from_millis(request.wait_ms);
    let remaining = |until: Instant| {
        u64::try_from(until.saturating_duration_since(Instant::now()).as_millis())
            .unwrap_or(u64::MAX)
    };
    loop {
        let mut batch = Batch {
            through: import.cursor,
            ..Batch::default()
        };
        let mut params = ReadServerParams {
            instance_id: instance_id.clone(),
            after: import.cursor,
            ack: Some(import.cursor),
            max_entries: page_entries,
            wait_ms: remaining(deadline).min(max_wait),
            stderr_tail_bytes: 0,
        };
        let Some(page) = read(ctx, &client, &params).await? else {
            return Ok(import.result(None));
        };
        let mut available = page.end;
        reader.read(page, &mut batch)?;
        // Start the batching window only after the first frame. Control
        // frames end it at once; a quiet agent costs no timer loop.
        let window = Instant::now() + BATCH_WINDOW;
        while batch.stop.is_none()
            && batch.through > import.cursor
            && batch.through == available
            && batch.entries < page_entries
            && max_wait > 0
        {
            let wait = remaining(window).min(remaining(deadline)).min(max_wait);
            if wait == 0 {
                break;
            }
            params.after = batch.through;
            params.ack = None;
            params.max_entries = page_entries - batch.entries;
            params.wait_ms = wait;
            let Some(page) = read(ctx, &client, &params).await? else {
                break;
            };
            if page.entries.is_empty() {
                break;
            }
            available = page.end;
            reader.read(page, &mut batch)?;
        }
        import.execute(batch.steps).await?;
        import.events.extend(batch.gaps);
        if (batch.through > import.cursor || import.pending())
            && let Err(error) = import
                .commit(batch.through, false, batch.stop.clone())
                .await
        {
            return Err(pump_commit_failure(
                drafts,
                &request.session_id,
                &request.instance_id,
                import.cursor,
                error,
            )
            .await);
        }
        if batch.stop.is_some() || remaining(deadline) == 0 {
            return Ok(import.result(batch.stop));
        }
    }
}

/// Commit the run's open items. Store only; a retry returns the first result.
pub(in crate::worker::activities) async fn seal(
    state: &ActivityState,
    request: ExternalSealRequest,
) -> Result<ExternalSealResult, ActivityError> {
    seal_open_items(drafts(state)?, state.storage().blobs.as_ref(), request).await
}

/// Commit the open transcript items one instance left for a run, at the
/// request's expected head, and return the head after the commit. Nothing is
/// committed when the import holds no items of that run. The store is the
/// only party: a session closed without its controller seals the same way.
pub(crate) async fn seal_open_items(
    drafts: &dyn SessionDraftStore,
    blobs: &dyn BlobStore,
    request: ExternalSealRequest,
) -> Result<ExternalSealResult, ActivityError> {
    let stored = drafts
        .external_import_state(&request.session_id, &request.instance_id)
        .await
        .map_err(session_store_failure)?;
    let saved = checkpoint(stored.state)?;
    if saved.run_id != Some(request.run_id) {
        return Ok(ExternalSealResult {
            head: request.expected_head,
            output: None,
        });
    }
    let mut import = Import {
        session_id: &request.session_id,
        instance_id: &request.instance_id,
        drafts,
        blobs,
        state: saved,
        cursor: stored.cursor,
        head: request.expected_head.clone(),
        observed_at_ms: request.observed_at_ms,
        blocks: BTreeMap::new(),
        mutations: vec![],
        events: vec![],
    };
    let step = import.state.fold.seal_all();
    import.run(step).await?;
    import
        .commit(stored.cursor, true, None)
        .await
        .map_err(session_store_failure)?;
    Ok(ExternalSealResult {
        head: import.head,
        output: import.state.output,
    })
}

/// Where an instance's import stands, with a stop the controller has not seen.
pub(in crate::worker::activities) async fn position(
    state: &ActivityState,
    request: ExternalPositionRequest,
) -> Result<ExternalPumpResult, ActivityError> {
    let stored = drafts(state)?
        .external_import_state(&request.session_id, &request.instance_id)
        .await
        .map_err(session_store_failure)?;
    let saved = checkpoint(stored.state)?;
    let head = state
        .storage()
        .sessions
        .head(&request.session_id)
        .await
        .map_err(session_store_failure)?;
    let stop = if stored.cursor > request.cursor {
        saved.stop.unwrap_or_default()
    } else {
        ExternalPumpStop::default()
    };
    Ok(ExternalPumpResult {
        cursor: stored.cursor.max(request.cursor),
        head,
        stop,
    })
}

#[cfg(test)]
mod tests;
