use harness::{
    BlobRef, SessionId, SessionPosition,
    storage::{
        AppendSessionEvents, AppendSessionEventsResult, BlobEdge, BlobStoreError, CreateSession,
        ReadSessionEvents, SessionStore, SessionStoreError, StoredSessionEntry,
        UncommittedStoredEvent,
    },
};
use temporal_workflow::{DEFAULT_BOOTSTRAP_PAYLOAD_BUDGET_BYTES, SessionBootstrapPayloadTooLarge};
use temporalio_sdk::activities::ActivityError;

use crate::worker::{
    AppendEventsRequest, CreateOrLoadSessionRequest, CreateOrLoadSessionResult, PutBlobRequest,
    ReadBlobRequest, ReadBlobResult,
};

use super::{
    common::{activity_error, non_retryable_activity_error, session_store_failure},
    state::StorageActivityDeps,
};

pub(super) async fn create_or_load_session(
    deps: &StorageActivityDeps,
    request: CreateOrLoadSessionRequest,
) -> Result<CreateOrLoadSessionResult, ActivityError> {
    harness::storage::ensure_harness_blobs(deps.blobs.as_ref())
        .await
        .map_err(activity_error)?;
    // The gateway reserves the agent_ namespace for delegated sessions. A late
    // bootstrap may load such a reservation, but cannot recreate it as a root
    // after its owner discarded it.
    let record = if request
        .session_id
        .as_str()
        .starts_with(temporal_workflow::SUBAGENT_SESSION_ID_PREFIX)
    {
        deps.sessions
            .load_session(&request.session_id)
            .await
            .map_err(session_store_failure)?
            .ok_or_else(|| {
                non_retryable_activity_error(anyhow::anyhow!(
                    "missing delegated session reservation: {}",
                    request.session_id
                ))
            })?
    } else {
        let session = CreateSession {
            session_id: request.session_id.clone(),
            display_name_source: request.display_name_source,
            display_name: request.display_name.clone(),
            metadata: request.metadata.clone(),
            origin: None,
            delete_after_close_ms: request.delete_after_close_ms,
            created_at_ms: request.observed_at_ms,
        };
        let created = match (&deps.configs, request.chosen_config.clone()) {
            (Some(configs), Some(chosen_config)) => {
                configs
                    .create_session_with_config(
                        session,
                        harness::storage::SessionEngine::Core,
                        Some(chosen_config),
                    )
                    .await
            }
            _ => deps.sessions.create_session(session).await,
        };
        match created {
            Ok(record) => record,
            Err(SessionStoreError::SessionAlreadyExists { .. }) => deps
                .sessions
                .load_session(&request.session_id)
                .await
                .map_err(session_store_failure)?
                .ok_or_else(|| {
                    non_retryable_activity_error(anyhow::anyhow!(
                        "session disappeared after create conflict: {}",
                        request.session_id
                    ))
                })?,
            Err(error) => return Err(session_store_failure(error)),
        }
    };

    // Reduce checkpoint + authoritative tail *inside the activity* and return
    // only compact state, so neither the checkpoint bytes nor event history
    // crosses the Temporal activity boundary.
    let loaded =
        crate::checkpoint::load_reduction(deps.sessions.as_ref(), deps.blobs.as_ref(), &record)
            .await
            .map_err(reduction_failure)?;
    let checkpoint_due = crate::checkpoint::checkpoint_due(&loaded);
    let reduced = loaded.reduced;
    let fresh_session = loaded.fresh_session;
    if checkpoint_due
        && let Err(error) = crate::checkpoint::write_checkpoint(
            deps.sessions.as_ref(),
            deps.blobs.as_ref(),
            &record,
            &reduced,
            request.observed_at_ms,
        )
        .await
    {
        tracing::warn!(
            session_id = %request.session_id,
            error = %error,
            "session checkpoint write failed after bootstrap"
        );
    }
    let (core_state, replayed_event_count) = if fresh_session {
        (None, 0)
    } else {
        (Some(reduced.core_state), reduced.replayed_event_count)
    };

    let result = CreateOrLoadSessionResult {
        record,
        core_state,
        fresh_session,
        replayed_event_count,
    };

    guard_bootstrap_payload_size(&request.session_id, &result)?;
    Ok(result)
}

/// Reducing the log fails for one of two reasons. The store did not answer, which a
/// retry can outlast, or the stored log does not decode or apply, which it cannot.
fn reduction_failure(error: anyhow::Error) -> ActivityError {
    match error.downcast::<SessionStoreError>() {
        Ok(error) => session_store_failure(error),
        Err(error) => non_retryable_activity_error(error),
    }
}

/// Fail with a typed, diagnosable error if the compact bootstrap result would
/// still exceed the Temporal payload budget — instead of letting Temporal
/// reject the activity completion with an opaque `Complete result exceeds size
/// limit`.
fn guard_bootstrap_payload_size(
    session_id: &SessionId,
    result: &CreateOrLoadSessionResult,
) -> Result<(), ActivityError> {
    guard_bootstrap_payload_size_with_budget(
        session_id,
        result,
        DEFAULT_BOOTSTRAP_PAYLOAD_BUDGET_BYTES,
    )
}

fn guard_bootstrap_payload_size_with_budget(
    session_id: &SessionId,
    result: &CreateOrLoadSessionResult,
    budget_bytes: u64,
) -> Result<(), ActivityError> {
    let serialized = serde_json::to_vec(result).map_err(activity_error)?;
    let reduced_state_bytes = serialized.len() as u64;
    if reduced_state_bytes > budget_bytes {
        return Err(non_retryable_activity_error(
            SessionBootstrapPayloadTooLarge {
                session_id: session_id.clone(),
                reduced_state_bytes,
                budget_bytes,
                replayed_event_count: result.replayed_event_count,
            },
        ));
    }
    Ok(())
}

pub(super) async fn put_blob(
    deps: &StorageActivityDeps,
    request: PutBlobRequest,
) -> Result<BlobRef, ActivityError> {
    deps.blobs
        .put_bytes(request.bytes)
        .await
        .map_err(activity_error)
}

pub(super) async fn materialize_await_result(
    deps: &StorageActivityDeps,
    request: temporal_workflow::AwaitMaterializationRequest,
) -> Result<temporal_workflow::AwaitMaterializationResult, ActivityError> {
    if request.results.len() > 32 {
        return Err(activity_error(anyhow::anyhow!(
            "await materialization exceeds the 32-Promise limit"
        )));
    }

    // An `await` is one result, so the awaited payloads share one media
    // budget, in await order.
    let mut additional_context = Vec::new();
    let mut attachments = Vec::new();
    let mut file_budget = tools::attachments::MAX_FILE_ATTACHMENTS;
    let mut budget = harness::media::MAX_TOOL_MEDIA_ITEMS;
    let mut omitted = 0usize;
    for result in &request.results {
        if result.status != "resolved" {
            continue;
        }
        let Some(payload_ref) = &result.payload_ref else {
            continue;
        };
        let prepared =
            prepare_payload_context(deps, payload_ref, &mut budget, &mut file_budget).await?;
        additional_context.extend(prepared.entries);
        attachments.extend(prepared.attachments);
        omitted += prepared.omitted;
    }
    if omitted > 0 {
        additional_context.push(omission_note(deps, omitted, "await result").await?);
    }

    // Commands show their results as text, like the tools that run them.
    let as_text = request
        .results
        .iter()
        .any(|result| result.command.is_some());
    let mut texts = Vec::new();
    let mut results = Vec::with_capacity(request.results.len());
    let mut opaque_children = Vec::new();
    for result in request.results {
        let root = match result.status.as_str() {
            "resolved" => result
                .payload_ref
                .clone()
                .map(|blob_ref| ("output", blob_ref)),
            "failed" => result.error_ref.clone().map(|blob_ref| ("error", blob_ref)),
            _ => None,
        };
        let materialized = if let Some((field, blob_ref)) = root {
            let bytes = deps
                .blobs
                .read_bytes(&blob_ref)
                .await
                .map_err(activity_error)?;
            if as_text {
                texts.push(awaited_text(&result, Some(&bytes)));
            }
            let value = match serde_json::from_slice::<serde_json::Value>(&bytes) {
                Ok(json) => json,
                Err(_) => match String::from_utf8(bytes) {
                    Ok(text) => serde_json::Value::String(text),
                    Err(error) => {
                        let byte_len = error.as_bytes().len();
                        opaque_children.push(blob_ref.clone());
                        serde_json::json!({
                            "blob_ref": blob_ref,
                            "media_type": "application/octet-stream",
                            "byte_len": byte_len,
                        })
                    }
                },
            };
            Some((field, value))
        } else {
            if as_text {
                texts.push(awaited_text(&result, None));
            }
            None
        };
        let (output, error) = match materialized {
            Some(("output", value)) => (Some(value), None),
            Some(("error", value)) => (None, Some(value)),
            _ => (None, None),
        };
        results.push(tools::concurrency::AwaitPromiseOutput {
            promise_id: result.promise_id,
            status: result.status,
            output,
            error,
        });
    }

    let aggregate = tools::concurrency::AwaitOutput {
        outcome: request.outcome,
        results,
    };
    let aggregate_ref = deps
        .blobs
        .put_bytes(serde_json::to_vec(&aggregate).map_err(activity_error)?)
        .await
        .map_err(activity_error)?;
    if !opaque_children.is_empty()
        && let Some(blob_graph) = &deps.blob_graph
    {
        blob_graph
            .record_blob_edges(
                opaque_children
                    .into_iter()
                    .map(|child| BlobEdge::contains(aggregate_ref.clone(), child))
                    .collect(),
            )
            .await
            .map_err(activity_error)?;
    }
    let visible_ref = if as_text {
        let text = tools::concurrency::await_model_visible_text(request.outcome, &texts);
        let projection = tools::limits::projected(
            text.into_bytes(),
            tools::limits::ToolLimits::default().max_model_visible_output_bytes,
        );
        Some(
            deps.blobs
                .put_bytes(projection.bytes)
                .await
                .map_err(activity_error)?,
        )
    } else {
        None
    };
    Ok(temporal_workflow::AwaitMaterializationResult {
        result_ref: aggregate_ref,
        visible_ref,
        additional_context,
        attachments,
    })
}

fn awaited_text(
    result: &temporal_workflow::AwaitPromiseResult,
    body: Option<&[u8]>,
) -> tools::concurrency::AwaitedResult {
    let body = body.map(|bytes| {
        result
            .command
            .as_ref()
            .and_then(|_| tools::builtin::command_payload_text(bytes))
            .unwrap_or_else(|| String::from_utf8_lossy(bytes).into_owned())
    });
    tools::concurrency::AwaitedResult {
        promise_id: result.promise_id.clone(),
        command: result.command.clone(),
        status: result.status.clone(),
        body,
    }
}

#[derive(Default)]
struct PreparedAttachments {
    entries: Vec<harness::ContextEntryInput>,
    attachments: Vec<harness::Attachment>,
    omitted: usize,
}

/// Materialize typed result attachments. Only media is model input; file
/// references become completion metadata.
async fn prepare_payload_context(
    deps: &StorageActivityDeps,
    payload_ref: &BlobRef,
    media_budget: &mut usize,
    file_budget: &mut usize,
) -> Result<PreparedAttachments, ActivityError> {
    use tools::attachments::Attachment;
    let bytes = deps
        .blobs
        .read_bytes(payload_ref)
        .await
        .map_err(activity_error)?;
    let Ok(payload) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return Ok(PreparedAttachments::default());
    };
    let attachments = payload
        .get("attachments")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|item| serde_json::from_value::<Attachment>(item.clone()).ok());
    let mut prepared = PreparedAttachments::default();
    for attachment in attachments {
        match attachment {
            Attachment::Media(descriptor) => {
                let Some(admitted) = harness::media::MediaDescriptor::new(
                    descriptor.content_ref,
                    &descriptor.media_type,
                    descriptor.name.as_deref(),
                ) else {
                    continue;
                };
                if admitted.handle != descriptor.handle {
                    continue;
                }
                let info = match deps.blobs.stat_blob(&admitted.content_ref).await {
                    Ok(info) => info,
                    Err(harness::storage::BlobStoreError::NotFound { .. }) => {
                        prepared
                            .entries
                            .push(unavailable_attachment_note(deps, &admitted.handle).await?);
                        continue;
                    }
                    Err(error) => return Err(activity_error(error)),
                };
                if harness::media::admit_tool_media(Some(&admitted.media_type), info.byte_len)
                    .is_err()
                {
                    continue;
                }
                if *media_budget == 0 {
                    prepared.omitted += 1;
                    continue;
                }
                match deps.blobs.retain_blob(&admitted.content_ref).await {
                    Ok(()) => (),
                    Err(harness::storage::BlobStoreError::NotFound { .. }) => {
                        prepared
                            .entries
                            .push(unavailable_attachment_note(deps, &admitted.handle).await?);
                        continue;
                    }
                    Err(error) => return Err(activity_error(error)),
                }
                *media_budget -= 1;
                prepared.entries.push(admitted.context_entry());
                prepared.attachments.push(Attachment::Media(admitted));
            }
            Attachment::File(file) => {
                if *file_budget == 0 || !file.is_valid() {
                    continue;
                }
                match deps.blobs.retain_blob(&file.content_ref).await {
                    Ok(()) => (),
                    Err(harness::storage::BlobStoreError::NotFound { .. }) => {
                        prepared
                            .entries
                            .push(unavailable_attachment_note(deps, &file.handle).await?);
                        continue;
                    }
                    Err(error) => return Err(activity_error(error)),
                }
                *file_budget -= 1;
                prepared.attachments.push(Attachment::File(file));
            }
        }
    }
    Ok(prepared)
}

async fn unavailable_attachment_note(
    deps: &StorageActivityDeps,
    handle: &str,
) -> Result<harness::ContextEntryInput, ActivityError> {
    let text =
        format!("[Attachment {handle} could not be delivered: its stored content is unavailable.]");
    let content_ref = deps
        .blobs
        .put_bytes(text.clone().into_bytes())
        .await
        .map_err(activity_error)?;
    Ok(harness::ContextEntryInput {
        kind: harness::ContextEntryKind::Message {
            role: harness::ContextMessageRole::User,
        },
        content: harness::ContentRef::text(content_ref),
        preview: Some(text),
        origin: None,
        provenance_ref: None,
        token_estimate: None,
    })
}

/// A user-role text entry telling the model that media beyond the cap was
/// left out of one result.
async fn omission_note(
    deps: &StorageActivityDeps,
    omitted: usize,
    what: &str,
) -> Result<harness::ContextEntryInput, ActivityError> {
    let text = format!(
        "[{omitted} media item{} omitted: at most {} per {what}]",
        if omitted == 1 { "" } else { "s" },
        harness::media::MAX_TOOL_MEDIA_ITEMS
    );
    let content_ref = deps
        .blobs
        .put_bytes(text.clone().into_bytes())
        .await
        .map_err(activity_error)?;
    Ok(harness::ContextEntryInput {
        kind: harness::ContextEntryKind::Message {
            role: harness::ContextMessageRole::User,
        },
        content: harness::ContentRef::text(content_ref),
        preview: Some(text),
        origin: None,
        provenance_ref: None,
        token_estimate: None,
    })
}

/// Joined calls complete separately, so each promise's payload supplies its
/// own bounded supplements beside its own call result.
pub(super) async fn prepare_joined_context(
    deps: &StorageActivityDeps,
    request: temporal_workflow::JoinedContextPreparationRequest,
) -> Result<Vec<harness::PromiseContextEntries>, ActivityError> {
    let mut prepared = Vec::new();
    for result in request.results {
        if result.status != "resolved" {
            continue;
        }
        let Some(payload_ref) = result.payload_ref else {
            continue;
        };
        let Ok(promise_id) = harness::PromiseId::try_new(result.promise_id.clone()) else {
            continue;
        };
        let mut budget = harness::media::MAX_TOOL_MEDIA_ITEMS;
        let mut file_budget = tools::attachments::MAX_FILE_ATTACHMENTS;
        let PreparedAttachments {
            mut entries,
            attachments,
            omitted,
        } = prepare_payload_context(deps, &payload_ref, &mut budget, &mut file_budget).await?;
        if omitted > 0 {
            entries.push(omission_note(deps, omitted, "result").await?);
        }
        if !entries.is_empty() || !attachments.is_empty() {
            prepared.push(harness::PromiseContextEntries {
                promise_id,
                entries,
                attachments,
            });
        }
    }
    Ok(prepared)
}

/// The ingest check of a producer's reply, before it can reach the log. A ref that is
/// not a ref, a blob that is not there, or a payload that fails the binding's schema or
/// cannot be its call's text result all become a stable CAS-backed error the workflow
/// fails that promise with. Only a store that did not answer is an activity error, and
/// waiting that out is correct.
pub(super) async fn validate_workflow_tool_reply(
    deps: &StorageActivityDeps,
    request: temporal_workflow::WorkflowToolReplyValidationRequest,
) -> Result<temporal_workflow::WorkflowToolReplyValidationResult, ActivityError> {
    use harness::PromiseResolution;
    use temporal_workflow::WorkflowToolReplyValidationResult as ValidationResult;

    let invalid = |message: String| async {
        let error_ref = deps
            .blobs
            .put_bytes(message.into_bytes())
            .await
            .map_err(activity_error)?;
        Ok(ValidationResult::Invalid { error_ref })
    };

    let (what, reply_ref, reply_schema_ref) = match request.resolution {
        PromiseResolution::Resolved { payload_ref, .. } => {
            ("payload", payload_ref, request.reply_schema_ref)
        }
        PromiseResolution::Failed { error_ref, .. } => ("error", error_ref, None),
        PromiseResolution::Cancelled => return Ok(ValidationResult::Valid),
    };
    let Some(reply_ref) = reply_ref else {
        return match reply_schema_ref {
            Some(_) => {
                invalid("reply payload is required by the binding's reply schema".to_owned()).await
            }
            None => Ok(ValidationResult::Valid),
        };
    };
    // Renews the blob's grace period, so a collection sweep cannot take it before the
    // append that follows roots it.
    match deps.blobs.retain_blob(&reply_ref).await {
        Ok(()) => {}
        Err(BlobStoreError::NotFound { .. }) => {
            return invalid(format!("reply {what} {reply_ref} does not exist")).await;
        }
        Err(error) => return Err(activity_error(error)),
    }
    if reply_schema_ref.is_none() && !request.text_reply {
        return Ok(ValidationResult::Valid);
    }
    let bytes = match deps.blobs.read_bytes(&reply_ref).await {
        Ok(bytes) => bytes,
        Err(BlobStoreError::NotFound { .. }) => {
            return invalid(format!("reply {what} {reply_ref} does not exist")).await;
        }
        Err(error) => return Err(activity_error(error)),
    };
    let Some(reply_schema_ref) = reply_schema_ref else {
        return match std::str::from_utf8(&bytes) {
            Ok(_) => Ok(ValidationResult::Valid),
            Err(_) => {
                invalid(format!(
                    "reply {what} {reply_ref} is not text, and this tool's result must be"
                ))
                .await
            }
        };
    };
    // Admission checked the schema, so a problem with it here belongs to this binding
    // and fails its reply. It must not block the session.
    let schema_bytes = match deps.blobs.read_bytes(&reply_schema_ref).await {
        Ok(bytes) => bytes,
        Err(BlobStoreError::NotFound { .. }) => {
            return invalid(format!("reply schema {reply_schema_ref} does not exist")).await;
        }
        Err(error) => return Err(activity_error(error)),
    };
    let schema: serde_json::Value = match serde_json::from_slice(&schema_bytes) {
        Ok(schema) => schema,
        Err(error) => return invalid(format!("reply schema is not valid JSON: {error}")).await,
    };
    let validator = match jsonschema::validator_for(&schema) {
        Ok(validator) => validator,
        Err(error) => return invalid(format!("reply schema is unsupported: {error}")).await,
    };
    let payload: serde_json::Value = match serde_json::from_slice(&bytes) {
        Ok(payload) => payload,
        Err(error) => {
            return invalid(format!("reply payload is not valid JSON: {error}")).await;
        }
    };
    match validator.validate(&payload) {
        Ok(()) => Ok(ValidationResult::Valid),
        Err(error) => {
            invalid(format!(
                "reply payload does not match the binding's reply schema: {error}"
            ))
            .await
        }
    }
}

pub(super) async fn read_blob(
    deps: &StorageActivityDeps,
    request: ReadBlobRequest,
) -> Result<ReadBlobResult, ActivityError> {
    let bytes = deps
        .blobs
        .read_bytes(&request.blob_ref)
        .await
        .map_err(activity_error)?;
    Ok(ReadBlobResult { bytes })
}

pub(super) async fn native_submission(
    deps: &StorageActivityDeps,
    request: temporal_workflow::NativeSubmissionRequest,
) -> Result<Option<temporal_workflow::NativeSubmissionReceipt>, ActivityError> {
    let entry = deps
        .sessions
        .native_submission_event(&request.session_id, &request.submission_id)
        .await
        .map_err(session_store_failure)?;
    entry
        .map(|entry| {
            temporal_workflow::NativeSubmissionReceipt::from_event(&entry.event).ok_or_else(|| {
                non_retryable_activity_error(anyhow::anyhow!("invalid native submission event"))
            })
        })
        .transpose()
}

pub(super) async fn append_events(
    deps: &StorageActivityDeps,
    request: AppendEventsRequest,
) -> Result<AppendSessionEventsResult, ActivityError> {
    for text in harness::harness_written_texts(&request.events) {
        deps.blobs
            .put_bytes(text.into_bytes())
            .await
            .map_err(activity_error)?;
    }
    let append = AppendSessionEvents {
        session_id: request.session_id.clone(),
        expected_head: request.expected_head.clone(),
        events: request.events.clone(),
    };
    match deps.sessions.append(append).await {
        Ok(result) => {
            maybe_refresh_checkpoint_after_append(deps, &request.session_id, &result).await;
            Ok(result)
        }
        Err(error @ SessionStoreError::ExpectedHeadMismatch { .. })
            if !request.events.is_empty() =>
        {
            confirm_existing_append(deps.sessions.as_ref(), &request, error)
                .await
                .map_err(session_store_failure)
        }
        Err(error) => Err(session_store_failure(error)),
    }
}

/// Events between two looks at whether a session needs a new checkpoint.
const CHECKPOINT_LOOK_EVERY: u64 = 64;

async fn maybe_refresh_checkpoint_after_append(
    deps: &StorageActivityDeps,
    session_id: &SessionId,
    result: &AppendSessionEventsResult,
) {
    let appended_bytes = result
        .entries
        .iter()
        .map(|entry| serde_json::to_vec(entry).map_or(0, |bytes| bytes.len() as u64))
        .sum::<u64>();
    let terminal = result
        .entries
        .iter()
        .any(harness::storage::is_terminal_run_entry);
    // The tail limit is no exact number, so an append asks for the checkpoint only
    // now and then. Most of them come from the middle of a run.
    let last = result
        .entries
        .last()
        .map_or(0, |entry| entry.position.seq.as_u64());
    let first = last.saturating_sub(result.entries.len() as u64);
    if !terminal
        && appended_bytes < crate::checkpoint::CHECKPOINT_APPEND_BATCH_BYTE_THRESHOLD
        && first / CHECKPOINT_LOOK_EVERY == last / CHECKPOINT_LOOK_EVERY
    {
        return;
    }
    let Some(record) = deps.sessions.load_session(session_id).await.ok().flatten() else {
        return;
    };
    if record.engine != harness::storage::SessionEngine::Core {
        return;
    }
    let checkpoint_seq = deps
        .sessions
        .load_checkpoint(session_id)
        .await
        .ok()
        .flatten()
        .map(|checkpoint| checkpoint.through_seq);
    let tail_event_count = record.head.as_ref().map_or(0, |head| {
        head.seq
            .as_u64()
            .saturating_sub(checkpoint_seq.map_or(0, harness::EventSeq::as_u64))
    });
    if !terminal
        && tail_event_count < crate::checkpoint::CHECKPOINT_TAIL_EVENT_THRESHOLD
        && appended_bytes < crate::checkpoint::CHECKPOINT_APPEND_BATCH_BYTE_THRESHOLD
    {
        return;
    }
    let loaded = match crate::checkpoint::load_reduction(
        deps.sessions.as_ref(),
        deps.blobs.as_ref(),
        &record,
    )
    .await
    {
        Ok(loaded) => loaded,
        Err(error) => {
            tracing::warn!(session_id = %session_id, error = %error, "session checkpoint refresh load failed");
            return;
        }
    };
    let newly_terminal_seqs = result
        .entries
        .iter()
        .filter(|entry| harness::storage::is_terminal_run_entry(entry))
        .map(|entry| entry.position.seq)
        .collect::<Vec<_>>();
    let terminal_runs_due = terminal
        && crate::checkpoint::terminal_runs_checkpoint_due(
            &loaded.reduced.core_state,
            checkpoint_seq,
            &newly_terminal_seqs,
        );
    let tail_due = loaded.tail_event_count >= crate::checkpoint::CHECKPOINT_TAIL_EVENT_THRESHOLD
        || loaded.tail_encoded_bytes >= crate::checkpoint::CHECKPOINT_TAIL_BYTE_THRESHOLD
        || appended_bytes >= crate::checkpoint::CHECKPOINT_APPEND_BATCH_BYTE_THRESHOLD;
    if !terminal_runs_due && !tail_due {
        return;
    }
    let created_at_ms = result
        .entries
        .last()
        .map_or(record.updated_at_ms, |entry| entry.observed_at_ms);
    if let Err(error) = crate::checkpoint::write_checkpoint(
        deps.sessions.as_ref(),
        deps.blobs.as_ref(),
        &record,
        &loaded.reduced,
        created_at_ms,
    )
    .await
    {
        tracing::warn!(session_id = %session_id, error = %error, "session checkpoint refresh failed");
    }
}

async fn confirm_existing_append(
    store: &dyn SessionStore,
    request: &AppendEventsRequest,
    original_error: SessionStoreError,
) -> Result<AppendSessionEventsResult, SessionStoreError> {
    let page = store
        .read_after(ReadSessionEvents {
            session_id: request.session_id.clone(),
            after: request.expected_head.as_ref().map(|position| position.seq),
            limit: request.events.len(),
        })
        .await?;
    if !committed_entries_match_request(&request.expected_head, &page.entries, &request.events) {
        return Err(original_error);
    }

    Ok(AppendSessionEventsResult {
        entries: page.entries,
    })
}

fn committed_entries_match_request(
    expected_head: &Option<SessionPosition>,
    entries: &[StoredSessionEntry],
    events: &[UncommittedStoredEvent],
) -> bool {
    if entries.len() != events.len() {
        return false;
    }

    let mut previous_seq = expected_head
        .as_ref()
        .map(|position| position.seq.as_u64())
        .unwrap_or(0);
    entries.iter().zip(events).all(|(entry, event)| {
        let expected_seq = previous_seq.saturating_add(1);
        let matches = entry.position.seq.as_u64() == expected_seq
            && entry.observed_at_ms == event.observed_at_ms
            && entry.joins == event.joins
            && entry.event == event.event;
        previous_seq = expected_seq;
        matches
    })
}

#[cfg(test)]
async fn read_all_session_events(
    store: &dyn SessionStore,
    session_id: &SessionId,
) -> Result<Vec<StoredSessionEntry>, ActivityError> {
    let mut after = None;
    let mut entries = Vec::new();
    loop {
        let page = store
            .read_after(ReadSessionEvents {
                session_id: session_id.clone(),
                after,
                limit: 512,
            })
            .await
            .map_err(activity_error)?;
        after = page.next_after;
        entries.extend(page.entries);
        if page.complete {
            return Ok(entries);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::BTreeMap,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
    };

    use harness::{
        CoreAgentIoError, CoreAgentLlm, CoreAgentTools, LlmFinish, LlmGenerationFacts,
        LlmGenerationRequest, LlmGenerationResult, LlmGenerationStatus, ObservedToolCall,
        ToolBatchOutcome, ToolCallStatus, ToolId, ToolInvocationBatchRequest,
        ToolInvocationBatchResult, ToolInvocationResult, ToolName, WorkflowToolBinding,
        WorkflowToolInvocation, WorkflowToolInvocationId,
        storage::{BlobStore, InMemoryBlobStore, InMemorySessionStore, SessionPage, SessionRecord},
    };
    use serde_json::json;

    use super::*;

    fn test_event(
        observed_at_ms: u64,
        joins: impl IntoIterator<Item = (&'static str, &'static str)>,
        value: &str,
    ) -> UncommittedStoredEvent {
        UncommittedStoredEvent {
            observed_at_ms,
            joins: joins
                .into_iter()
                .map(|(key, value)| (key.to_owned(), value.to_owned()))
                .collect::<BTreeMap<_, _>>(),
            event: harness::CoreAgentCodec
                .encode_event(&harness::CoreAgentEvent::Environment(
                    harness::EnvironmentEvent::ActiveEnvironmentSet {
                        environment_id: harness::EnvironmentId::new(value),
                    },
                ))
                .expect("encode event"),
        }
    }

    async fn create_test_session(store: &InMemorySessionStore) -> SessionId {
        let session_id = SessionId::new("session-a");
        store
            .create_session(CreateSession {
                metadata: Default::default(),
                session_id: session_id.clone(),
                display_name_source: None,
                display_name: None,
                origin: None,
                delete_after_close_ms: None,
                created_at_ms: 1,
            })
            .await
            .expect("create session");
        session_id
    }

    async fn read_all(store: &InMemorySessionStore, session_id: &SessionId) -> SessionPage {
        store
            .read_after(ReadSessionEvents {
                session_id: session_id.clone(),
                after: None,
                limit: 16,
            })
            .await
            .expect("read session events")
    }

    /// Minimal LLM stub: the bootstrap-volume test never requests a run, so
    /// generation must never be reached.
    struct UnreachableLlm;

    #[async_trait::async_trait]
    impl harness::CoreAgentLlm for UnreachableLlm {
        async fn generate(
            &self,
            _request: harness::LlmGenerationRequest,
        ) -> Result<harness::LlmGenerationResult, harness::CoreAgentIoError> {
            panic!("bootstrap-volume test must not generate")
        }
    }

    struct WorkflowToolLlm {
        generations: AtomicUsize,
        tool_calls: Vec<ObservedToolCall>,
    }

    #[async_trait::async_trait]
    impl CoreAgentLlm for WorkflowToolLlm {
        async fn generate(
            &self,
            request: LlmGenerationRequest,
        ) -> Result<LlmGenerationResult, CoreAgentIoError> {
            let first = self.generations.fetch_add(1, Ordering::SeqCst) == 0;
            Ok(LlmGenerationResult {
                run_id: request.run_id,
                turn_id: request.turn_id,
                status: LlmGenerationStatus::Succeeded,
                failure_ref: None,
                rejected_entry_ids: Vec::new(),
                context_entries: Vec::new(),
                facts: LlmGenerationFacts {
                    duration_ms: None,
                    provider_response_id: Some(format!("tool-response-{}", request.turn_id)),
                    finish: if first {
                        LlmFinish::ToolCalls
                    } else {
                        LlmFinish::Stop
                    },
                    usage: None,
                    tool_calls: if first {
                        self.tool_calls.clone()
                    } else {
                        Default::default()
                    },
                    approval_requests: Vec::new(),
                    context_token_estimate: None,
                },
            })
        }
    }

    struct WorkflowToolTools {
        universe_id: uuid::Uuid,
        bindings: BTreeMap<ToolId, WorkflowToolBinding>,
    }

    #[async_trait::async_trait]
    impl CoreAgentTools for WorkflowToolTools {
        async fn invoke_batch(
            &self,
            request: ToolInvocationBatchRequest,
        ) -> Result<ToolBatchOutcome, CoreAgentIoError> {
            let results = request
                .calls
                .iter()
                .map(|call| {
                    let binding = self
                        .bindings
                        .get(call.tool_id.as_ref().expect("admitted tool id"))
                        .expect("test tool call must have a durable workflow-tool binding");
                    let invocation = WorkflowToolInvocation {
                        invocation_id: WorkflowToolInvocationId::for_call(
                            self.universe_id,
                            &request.session_id,
                            request.run_id,
                            request.turn_id,
                            request.batch_id,
                            &call.call_id,
                            &binding.binding_fingerprint,
                        ),
                        workflow_tool_id: binding.definition.workflow_tool_id.clone(),
                        semantic_type: binding.definition.semantic_type.clone(),
                        schema_revision: binding.definition.schema_revision,
                        binding_fingerprint: binding.binding_fingerprint.clone(),
                        session_universe_id: self.universe_id,
                        session_id: request.session_id.clone(),
                        run_id: request.run_id,
                        turn_id: request.turn_id,
                        tool_batch_id: request.batch_id,
                        tool_call_id: call.call_id.clone(),
                        arguments_ref: call.arguments_ref.clone(),
                        execution_context_ref: None,
                        completion_promises: None,
                    };
                    ToolInvocationResult {
                        attachments: Vec::new(),
                        duration_ms: None,
                        output_bytes: None,
                        truncated: false,
                        call_id: call.call_id.clone(),
                        status: ToolCallStatus::Succeeded,
                        output_ref: Some(BlobRef::from_bytes(b"accepted")),
                        model_visible_context_entries: vec![
                            ToolInvocationResult::tool_result_context_entry(
                                &call.call_id,
                                ToolCallStatus::Succeeded,
                                BlobRef::from_bytes(b"accepted"),
                            ),
                        ],
                        error_ref: None,
                        effects: vec![harness::workflow_tool_invoke_effect(&invocation)],
                    }
                })
                .collect();
            Ok(ToolBatchOutcome::completed(ToolInvocationBatchResult {
                run_id: request.run_id,
                turn_id: request.turn_id,
                batch_id: request.batch_id,
                results,
            }))
        }
    }

    fn volume_session_config() -> harness::SessionConfig {
        harness::SessionConfig::new(harness::ModelSelection {
            api_kind: harness::ProviderApiKind::OpenAiResponses,
            provider_id: "openai".to_owned(),
            model: "gpt-test".to_owned(),
        })
    }

    /// Regression: a session whose durable log is far larger than the compact
    /// bootstrap budget rehydrates successfully through the compact path, and
    /// the full event log never appears in the activity result.
    #[tokio::test(flavor = "current_thread")]
    async fn bootstrap_returns_compact_state_for_large_log() {
        use test_support::{DriveCommand, RunnerStores, SessionRunner};

        let store = Arc::new(InMemorySessionStore::new());
        let blobs: Arc<dyn harness::storage::BlobStore> = Arc::new(InMemoryBlobStore::new());
        let session_id = SessionId::new("bridge_large_session");
        store
            .create_session(CreateSession {
                metadata: Default::default(),
                session_id: session_id.clone(),
                display_name_source: None,
                display_name: None,
                origin: None,
                delete_after_close_ms: None,
                created_at_ms: 1,
            })
            .await
            .expect("create session");

        let runner = SessionRunner::new(
            RunnerStores::new(store.clone(), blobs.clone()),
            Arc::new(UnreachableLlm),
        );
        runner
            .drive_command(DriveCommand {
                session_id: session_id.clone(),
                observed_at_ms: 10,
                command: harness::CoreAgentCommand::OpenSession {
                    config: volume_session_config(),
                    origin: Default::default(),
                },
                max_steps: None,
            })
            .await
            .expect("open session");

        // Repeatedly upsert the SAME keyed entry with sizeable previews. Each
        // upsert appends a context-applied event to the durable log but replaces
        // the prior active entry for that key, so the log grows without bound
        // while active context stays at a single entry: a long-lived session
        // whose durable log dwarfs its reduced state.
        let big_preview = "x".repeat(2_048);
        let upsert_count = 600u64;
        for index in 0..upsert_count {
            runner
                .drive_command(DriveCommand {
                    session_id: session_id.clone(),
                    observed_at_ms: 100 + index,
                    command: harness::CoreAgentCommand::UpsertContext {
                        expected_revision: None,
                        key: harness::ContextEntryKey::new("note.live"),
                        entry: harness::ContextEntryInput {
                            kind: harness::ContextEntryKind::ProviderOpaque,
                            content: harness::ContentRef {
                                content_ref: harness::BlobRef::from_bytes(
                                    format!("note-content-{index}").as_bytes(),
                                ),
                                media_type: Some("application/json".to_owned()),
                                provider_kind: None,
                            },
                            preview: Some(big_preview.clone()),
                            origin: None,
                            provenance_ref: None,
                            token_estimate: None,
                        },
                    },
                    max_steps: None,
                })
                .await
                .expect("upsert context");
        }

        let raw_log = read_all_session_events(store.as_ref(), &session_id)
            .await
            .expect("read raw log");
        let raw_log_bytes = serde_json::to_vec(&raw_log)
            .expect("serialize raw log")
            .len();

        let deps = storage_deps(store.clone());
        let result = create_or_load_session(
            &deps,
            CreateOrLoadSessionRequest {
                metadata: Default::default(),
                display_name_source: None,
                display_name: None,
                session_id: session_id.clone(),
                delete_after_close_ms: None,
                chosen_config: None,
                observed_at_ms: 2,
            },
        )
        .await
        .expect("cold bootstrap succeeds via compact path");

        // The activity result must be far smaller than the raw event log it was
        // reduced from.
        let result_bytes = serde_json::to_vec(&result).expect("serialize result").len();

        // The compact result carries reduced state, not the raw log.
        let core_state = result.core_state.expect("reduced state present");
        assert!(result.replayed_event_count >= upsert_count);
        // Active context stays tiny (the single replaced keyed entry) even
        // though the log accumulated hundreds of applied events.
        assert!(
            core_state.context.entries.len() < 8,
            "active context should stay small, got {}",
            core_state.context.entries.len()
        );
        assert!(
            result_bytes * 4 < raw_log_bytes,
            "compact result ({result_bytes} bytes) should be far smaller than raw log \
             ({raw_log_bytes} bytes)"
        );
        // And it stays under the bootstrap budget.
        assert!((result_bytes as u64) < temporal_workflow::DEFAULT_BOOTSTRAP_PAYLOAD_BUDGET_BYTES,);
    }

    #[test]
    fn a_log_that_will_not_reduce_is_final_and_a_store_outage_is_not() {
        let is_final = |error: anyhow::Error| match reduction_failure(error) {
            ActivityError::Application(failure) => failure.is_non_retryable(),
            other => panic!("expected application failure, got {other:?}"),
        };
        assert!(is_final(anyhow::anyhow!(
            "effective session log has a gap after seq 3"
        )));
        assert!(!is_final(anyhow::Error::new(SessionStoreError::Store {
            message: "connection refused".to_owned(),
        })));
    }

    /// The size guard fires with a typed error when the reduced result would
    /// exceed the budget, instead of letting Temporal reject it opaquely.
    #[test]
    fn bootstrap_size_guard_rejects_oversized_result() {
        let session_id = SessionId::new("oversized");
        let result = CreateOrLoadSessionResult {
            record: SessionRecord {
                engine: Default::default(),
                revision: 1,
                summary: Default::default(),
                metadata: Default::default(),
                session_id: session_id.clone(),
                display_name_source: None,
                display_name: None,
                lifecycle_status: harness::storage::SessionLifecycleStatus::New,
                closed_at_seq: None,
                closed_at_ms: None,
                activity: Default::default(),
                retention_root_session_id: session_id.clone(),
                delete_after_close_ms: None,
                delete_at_ms: None,
                lifecycle_controlled: false,
                head: None,
                source_session_id: None,
                source_seq: None,
                origin: None,
                created_at_ms: 1,
                updated_at_ms: 1,
            },
            core_state: Some(harness::CoreAgentState::new()),
            fresh_session: true,
            replayed_event_count: 0,
        };

        let serialized = serde_json::to_vec(&result).unwrap().len() as u64;
        assert!(serialized > 1, "fixture should be non-trivially sized");

        // Within budget: passes.
        guard_bootstrap_payload_size_with_budget(&session_id, &result, serialized + 1)
            .expect("within-budget result should pass");

        // Budget below serialized size: typed rejection.
        let err = guard_bootstrap_payload_size_with_budget(&session_id, &result, serialized - 1)
            .expect_err("oversized result should be rejected");
        match err {
            ActivityError::Application(failure) => {
                assert!(failure.is_non_retryable());
                let typed = failure
                    .source_error()
                    .downcast_ref::<SessionBootstrapPayloadTooLarge>()
                    .expect("expected typed SessionBootstrapPayloadTooLarge");
                assert_eq!(typed.session_id, session_id);
                assert_eq!(typed.budget_bytes, serialized - 1);
            }
            other => panic!("expected application failure, got {other:?}"),
        }
    }

    fn storage_deps(store: Arc<InMemorySessionStore>) -> StorageActivityDeps {
        let sessions: Arc<dyn SessionStore> = store;
        let blobs: Arc<dyn BlobStore> = Arc::new(InMemoryBlobStore::new());
        StorageActivityDeps {
            configs: None,
            drafts: None,
            sessions,
            blobs,
            blob_graph: None,
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn native_receipt_survives_full_replay_and_checkpoint_without_growing_state() {
        use harness::{
            AcceptedRunEvent, CoreAgentEvent, CoreAgentLifecycleEvent, RunEvent, RunId, RunSource,
            SubmissionId,
        };
        let store = Arc::new(InMemorySessionStore::new());
        let session_id = create_test_session(&store).await;
        let deps = storage_deps(store.clone());
        let mut events = Vec::new();
        let mut push = |event, joins| {
            events.push(
                harness::CoreAgentCodec
                    .encode_uncommitted(&harness::UncommittedCoreAgentEvent {
                        event,
                        joins,
                        observed_at_ms: 10,
                    })
                    .unwrap(),
            );
        };
        push(
            CoreAgentEvent::Lifecycle(CoreAgentLifecycleEvent::Opened {
                config: volume_session_config(),
                origin: Default::default(),
            }),
            Default::default(),
        );
        for n in 1..=300 {
            let run_id = RunId::new(n);
            let submission_id = Some(SubmissionId::new(format!("key-{n}")));
            let joins = harness::CoreAgentJoins {
                run_id: Some(run_id),
                submission_id: submission_id.clone(),
                ..Default::default()
            };
            push(
                CoreAgentEvent::Run(RunEvent::Accepted(AcceptedRunEvent {
                    run_id,
                    submission_id,
                    source: RunSource::Input { input: Vec::new() },
                    run_config: Default::default(),
                    model_facts: Default::default(),
                    prepare_at_start: false,
                    config_revision: 0,
                    notify_on_terminal: Vec::new(),
                    requested_by: None,
                })),
                joins.clone(),
            );
            push(
                CoreAgentEvent::Run(RunEvent::QueuedCancelled {
                    run_id,
                    requested_by: None,
                }),
                joins,
            );
        }
        let first = events[1].clone();
        store
            .append(AppendSessionEvents {
                session_id: session_id.clone(),
                expected_head: None,
                events,
            })
            .await
            .unwrap();
        let head = store.head(&session_id).await.unwrap();
        let request = CreateOrLoadSessionRequest {
            metadata: Default::default(),
            display_name_source: None,
            display_name: None,
            session_id: session_id.clone(),
            delete_after_close_ms: None,
            chosen_config: None,
            observed_at_ms: 11,
        };
        for expected_count in [601, 0] {
            let loaded = create_or_load_session(&deps, request.clone())
                .await
                .unwrap();
            assert_eq!(loaded.replayed_event_count, expected_count);
            let state = loaded.core_state.unwrap();
            assert_eq!(state.runs.finished.len(), 256);
            assert!(state.runs.is_pruned(RunId::new(1)));
            assert!(temporal_workflow::native_history_needed(&state));
            let receipt = native_submission(
                &deps,
                temporal_workflow::NativeSubmissionRequest {
                    session_id: session_id.clone(),
                    submission_id: SubmissionId::new("key-1"),
                },
            )
            .await
            .unwrap()
            .unwrap();
            assert!(serde_json::to_vec(&receipt).unwrap().len() < 128);
            assert!(
                matches!(receipt, temporal_workflow::NativeSubmissionReceipt::Run { run_id, .. } if run_id == RunId::new(1))
            );
        }
        // Even a writer using the current head cannot append a duplicate.
        let error = store
            .append(AppendSessionEvents {
                session_id: session_id.clone(),
                expected_head: head.clone(),
                events: vec![first],
            })
            .await
            .unwrap_err();
        assert!(matches!(error, SessionStoreError::DataRejected { .. }));
        assert_eq!(store.head(&session_id).await.unwrap(), head);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_delayed_delegated_bootstrap_cannot_recreate_a_discarded_child() {
        let store = Arc::new(InMemorySessionStore::new());
        let id = temporal_workflow::subagent_child_session_id("late-prepare");
        let error = create_or_load_session(
            &storage_deps(store.clone()),
            CreateOrLoadSessionRequest {
                session_id: id.clone(),
                display_name_source: None,
                display_name: None,
                metadata: Default::default(),
                delete_after_close_ms: None,
                chosen_config: None,
                observed_at_ms: 1,
            },
        )
        .await
        .unwrap_err();
        assert!(matches!(error, ActivityError::Application(failure) if failure.is_non_retryable()));
        assert!(store.load_session(&id).await.unwrap().is_none());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn attachment_store_failures_retry_instead_of_silently_losing_selected_media() {
        struct FailingStatStore(harness::storage::InMemoryBlobStore);
        #[async_trait::async_trait]
        impl harness::storage::BlobStore for FailingStatStore {
            async fn put_bytes(
                &self,
                bytes: Vec<u8>,
            ) -> Result<BlobRef, harness::storage::BlobStoreError> {
                self.0.put_bytes(bytes).await
            }
            async fn read_bytes(
                &self,
                reference: &BlobRef,
            ) -> Result<Vec<u8>, harness::storage::BlobStoreError> {
                self.0.read_bytes(reference).await
            }
            async fn has_blob(
                &self,
                reference: &BlobRef,
            ) -> Result<bool, harness::storage::BlobStoreError> {
                self.0.has_blob(reference).await
            }
            async fn stat_blob(
                &self,
                _reference: &BlobRef,
            ) -> Result<harness::storage::BlobInfo, harness::storage::BlobStoreError> {
                Err(harness::storage::BlobStoreError::Store {
                    message: "temporary storage outage".into(),
                })
            }
        }
        let mut deps = storage_deps(Arc::new(InMemorySessionStore::new()));
        deps.blobs = Arc::new(FailingStatStore(harness::storage::InMemoryBlobStore::new()));
        let reference = deps.blobs.put_bytes(b"image".to_vec()).await.unwrap();
        let media = harness::Attachment::Media(
            harness::media::MediaDescriptor::new(reference, "image/png", None).unwrap(),
        );
        let payload = deps
            .blobs
            .put_bytes(serde_json::to_vec(&json!({"attachments":[media]})).unwrap())
            .await
            .unwrap();
        let error = match prepare_payload_context(&deps, &payload, &mut 8, &mut 128).await {
            Err(error) => error,
            Ok(_) => panic!("a storage outage must not masquerade as successful delivery"),
        };
        let ActivityError::Application(error) = error else {
            panic!("expected retryable activity failure")
        };
        assert!(!error.is_non_retryable());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn joined_and_awaited_file_attachments_are_metadata_without_media_input() {
        use tools::attachments::Attachment;
        let deps = storage_deps(Arc::new(InMemorySessionStore::new()));
        let blob = deps.blobs.put_bytes(b"report".to_vec()).await.unwrap();
        let reference = harness::FileAttachment::new(
            blob.clone(),
            "report.txt".into(),
            Some("text/plain".into()),
        );
        let payload = deps
            .blobs
            .put_bytes(
                serde_json::to_vec(&json!({
                    "output": format!("[report]({})", reference.handle),
                    "attachments": [Attachment::File(reference.clone())],
                }))
                .unwrap(),
            )
            .await
            .unwrap();
        let resolved = temporal_workflow::AwaitPromiseResult {
            promise_id: "promise_1".into(),
            status: "resolved".into(),
            payload_ref: Some(payload),
            error_ref: None,
            command: None,
        };
        let joined = prepare_joined_context(
            &deps,
            temporal_workflow::JoinedContextPreparationRequest {
                results: vec![resolved.clone()],
            },
        )
        .await
        .unwrap();
        assert_eq!(joined.len(), 1);
        assert!(
            joined[0].entries.is_empty(),
            "file links must not become user messages"
        );
        assert_eq!(
            joined[0].attachments,
            vec![Attachment::File(reference.clone())]
        );
        let awaited = materialize_await_result(
            &deps,
            temporal_workflow::AwaitMaterializationRequest {
                outcome: temporal_workflow::AwaitOutcome::Terminal,
                results: vec![resolved],
            },
        )
        .await
        .unwrap();
        assert!(awaited.additional_context.is_empty());
        assert_eq!(awaited.attachments, joined[0].attachments);
        assert!(
            harness::storage::collect_blob_refs(
                &serde_json::to_value(&awaited.attachments).unwrap()
            )
            .contains(&blob)
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn file_attachment_admission_is_independent_of_media_budget_and_rejects_forgery() {
        use tools::attachments::Attachment;
        let deps = storage_deps(Arc::new(InMemorySessionStore::new()));
        let blob = deps.blobs.put_bytes(b"%PDF report".to_vec()).await.unwrap();
        let reference = harness::FileAttachment::new(
            blob.clone(),
            "report.pdf".into(),
            Some("application/pdf".into()),
        );
        let mut forged = reference.clone();
        forged.content_ref = BlobRef::from_bytes(b"not recorded");
        let payload = deps.blobs.put_bytes(serde_json::to_vec(&json!({"attachments": [
            Attachment::File(forged), Attachment::File(reference.clone()),
            Attachment::Media(harness::media::MediaDescriptor::new(blob, "application/pdf", None).unwrap()),
        ]})).unwrap()).await.unwrap();
        let prepared = prepare_payload_context(&deps, &payload, &mut 0, &mut 1)
            .await
            .unwrap();
        assert_eq!(
            prepared.attachments,
            vec![Attachment::File(reference.clone())]
        );
        assert!(prepared.entries.is_empty());
        assert_eq!(prepared.omitted, 1);
        let no_files = prepare_payload_context(&deps, &payload, &mut 1, &mut 0)
            .await
            .unwrap();
        assert!(
            no_files
                .attachments
                .iter()
                .all(|item| matches!(item, Attachment::Media(_)))
        );
        assert_eq!(no_files.entries.len(), 1);
    }

    /// A producer writes reply payloads, so what it lists is untrusted: a ref that
    /// does not decode drops that one attachment and leaves the rest of the reply.
    #[tokio::test(flavor = "current_thread")]
    async fn a_listed_attachment_with_a_malformed_ref_is_dropped_on_its_own() {
        use tools::attachments::Attachment;
        let deps = storage_deps(Arc::new(InMemorySessionStore::new()));
        let blob = deps.blobs.put_bytes(b"%PDF report".to_vec()).await.unwrap();
        let reference = harness::FileAttachment::new(blob, "report.pdf".into(), None);
        let malformed = |content_ref: &str| {
            json!({
                "kind": "file",
                "data": { "handle": "file:x", "content_ref": content_ref, "name": "n" },
            })
        };
        let payload = deps
            .blobs
            .put_bytes(
                serde_json::to_vec(&json!({"attachments": [
                    malformed("short"),
                    malformed(&format!("sha256:{}", "A".repeat(64))),
                    Attachment::File(reference.clone()),
                ]}))
                .unwrap(),
            )
            .await
            .unwrap();
        let prepared = prepare_payload_context(&deps, &payload, &mut 1, &mut 8)
            .await
            .unwrap();
        assert_eq!(prepared.attachments, vec![Attachment::File(reference)]);
        assert!(prepared.entries.is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn joined_context_keeps_admitted_listed_blobs_in_order() {
        let deps = storage_deps(Arc::new(InMemorySessionStore::new()));
        let png = deps
            .blobs
            .put_bytes(b"\x89PNG\r\n\x1a\n....".to_vec())
            .await
            .expect("png");
        let pdf = deps
            .blobs
            .put_bytes(b"%PDF-1.7 report".to_vec())
            .await
            .expect("pdf");
        let missing = harness::BlobRef::from_bytes(b"never stored");
        let describe = |blob_ref: &harness::BlobRef, media_type: &str, name: &str| {
            json!({"kind": "media", "data": {
                "handle": harness::media::media_handle(blob_ref),
                "content_ref": blob_ref,
                "media_type": media_type,
                "kind": if media_type == "application/pdf" { "document" } else { "image" },
                "name": name,
            }})
        };
        let payload = deps
            .blobs
            .put_bytes(
                serde_json::to_vec(&json!({
                    "status": "completed",
                    "output": "see the render",
                    "attachments": [
                        describe(&pdf, "application/pdf", "report.pdf"),
                        describe(&missing, "image/png", "gone.png"),
                        describe(&png, "image/svg+xml", "vector.svg"),
                        {"not": "a descriptor"},
                        describe(&png, "image/png", "render.png"),
                    ]
                }))
                .expect("payload"),
            )
            .await
            .expect("payload blob");
        let text_payload = deps
            .blobs
            .put_bytes(b"plain text payload".to_vec())
            .await
            .expect("text payload");

        let prepared = prepare_joined_context(
            &deps,
            temporal_workflow::JoinedContextPreparationRequest {
                results: vec![
                    temporal_workflow::AwaitPromiseResult {
                        promise_id: "promise_1".to_owned(),
                        status: "resolved".to_owned(),
                        payload_ref: Some(payload),
                        error_ref: None,
                        command: None,
                    },
                    temporal_workflow::AwaitPromiseResult {
                        promise_id: "promise_2".to_owned(),
                        status: "resolved".to_owned(),
                        payload_ref: Some(text_payload),
                        error_ref: None,
                        command: None,
                    },
                    temporal_workflow::AwaitPromiseResult {
                        promise_id: "promise_3".to_owned(),
                        status: "failed".to_owned(),
                        payload_ref: None,
                        error_ref: None,
                        command: None,
                    },
                ],
            },
        )
        .await
        .expect("prepare");

        assert_eq!(prepared.len(), 1, "{prepared:?}");
        assert_eq!(prepared[0].promise_id.as_str(), "promise_1");
        let previews = prepared[0]
            .entries
            .iter()
            .map(|entry| entry.preview.clone().unwrap_or_default())
            .collect::<Vec<_>>();
        assert_eq!(
            previews,
            vec![
                "[document: report.pdf]".to_owned(),
                format!(
                    "[Attachment {} could not be delivered: its stored content is unavailable.]",
                    harness::media::media_handle(&missing)
                ),
                "[image: render.png]".to_owned(),
            ]
        );
        assert_eq!(prepared[0].entries[2].content.content_ref, png);
        assert_eq!(
            prepared[0].entries[2].content.media_type.as_deref(),
            Some("image/png")
        );
    }

    /// An `await` is one result: its awaited payloads share one media
    /// budget, in await order, and the model is told what was left out.
    #[tokio::test(flavor = "current_thread")]
    async fn await_materialization_caps_media_across_promises_with_a_note() {
        let deps = storage_deps(Arc::new(InMemorySessionStore::new()));
        let mut payloads = Vec::new();
        for promise in 0..2u8 {
            let mut media = Vec::new();
            for index in 0..5u8 {
                let blob = deps
                    .blobs
                    .put_bytes(vec![0x89, b'P', b'N', b'G', promise, index])
                    .await
                    .expect("png");
                media.push(json!({"kind": "media", "data": {
                    "handle": harness::media::media_handle(&blob),
                    "content_ref": blob,
                    "media_type": "image/png",
                    "kind": "image",
                    "name": format!("p{promise}-{index}.png"),
                }}));
            }
            let payload = deps
                .blobs
                .put_bytes(
                    serde_json::to_vec(&json!({"status": "completed", "attachments": media}))
                        .unwrap(),
                )
                .await
                .expect("payload");
            payloads.push(payload);
        }
        let materialized = materialize_await_result(
            &deps,
            temporal_workflow::AwaitMaterializationRequest {
                outcome: temporal_workflow::AwaitOutcome::Terminal,
                results: payloads
                    .iter()
                    .enumerate()
                    .map(|(index, payload)| temporal_workflow::AwaitPromiseResult {
                        promise_id: format!("promise_{index}"),
                        status: "resolved".to_owned(),
                        payload_ref: Some(payload.clone()),
                        error_ref: None,
                        command: None,
                    })
                    .collect(),
            },
        )
        .await
        .expect("materialize");
        let previews = materialized
            .additional_context
            .iter()
            .map(|entry| entry.preview.clone().unwrap_or_default())
            .collect::<Vec<_>>();
        assert_eq!(previews.len(), harness::media::MAX_TOOL_MEDIA_ITEMS + 1);
        assert_eq!(previews[0], "[image: p0-0.png]");
        assert_eq!(previews[7], "[image: p1-2.png]");
        assert_eq!(
            previews[8],
            "[2 media items omitted: at most 8 per await result]"
        );
        let note = &materialized.additional_context[8];
        assert_eq!(note.content.media_type.as_deref(), Some("text/plain"));
    }

    /// Commands show their results as text, like the tools that run them, and whatever
    /// was awaited beside them joins in. Nothing changes for results without commands.
    #[tokio::test(flavor = "current_thread")]
    async fn an_await_that_names_a_command_is_shown_as_text() {
        let deps = storage_deps(Arc::new(InMemorySessionStore::new()));
        let put = async |bytes: &[u8]| deps.blobs.put_bytes(bytes.to_vec()).await.unwrap();
        let built = put(&serde_json::to_vec(&json!({
            "status": "failed", "promise": null, "exit_code": 2,
            "stdout": "compiling\n", "stderr": "",
        }))
        .unwrap())
        .await;
        let lost = put(b"The result of this command is lost: it restarted.").await;
        let review = put(br#"{"output":"looks good"}"#).await;
        let result = |number: u64, status: &str, command: Option<&str>| {
            temporal_workflow::AwaitPromiseResult {
                promise_id: format!("promise_{number}"),
                status: status.to_owned(),
                payload_ref: None,
                error_ref: None,
                command: command.map(str::to_owned),
            }
        };
        let results = vec![
            temporal_workflow::AwaitPromiseResult {
                payload_ref: Some(built),
                ..result(1, "resolved", Some("make"))
            },
            result(2, "pending", Some("make docs")),
            temporal_workflow::AwaitPromiseResult {
                error_ref: Some(lost),
                ..result(3, "failed", Some("npm test"))
            },
            result(4, "cancelled", Some("npm run dev")),
            temporal_workflow::AwaitPromiseResult {
                payload_ref: Some(review),
                ..result(5, "resolved", None)
            },
            result(6, "resolved", None),
        ];
        let materialize = async |results| {
            materialize_await_result(
                &deps,
                temporal_workflow::AwaitMaterializationRequest {
                    outcome: temporal_workflow::AwaitOutcome::Timeout,
                    results,
                },
            )
            .await
            .expect("materialize")
        };

        let mixed = materialize(results.clone()).await;

        let visible = mixed.visible_ref.expect("text for the model");
        assert_eq!(
            deps.blobs.read_text(&visible).await.unwrap(),
            "[The waiting time is over.]\n\n\
             promise_1 `make`:\ncompiling\n\n[exited with code 2]\n\n\
             promise_2 `make docs`: still running\n\n\
             promise_3 `npm test`: failed\nThe result of this command is lost: it restarted.\n\n\
             promise_4 `npm run dev`: stopped\n\n\
             promise_5: resolved\n{\"output\":\"looks good\"}\n\n\
             promise_6: resolved"
        );
        // Scripts and people still get the structured results.
        let structured: serde_json::Value =
            serde_json::from_slice(&deps.blobs.read_bytes(&mixed.result_ref).await.unwrap())
                .unwrap();
        assert_eq!(structured["results"].as_array().unwrap().len(), 6);
        assert_eq!(structured["results"][0]["output"]["exit_code"], 2);

        let without_commands = materialize(results[4..].to_vec()).await;
        assert_eq!(without_commands.visible_ref, None);
    }

    /// Several long results together stay within what one result may show.
    #[tokio::test(flavor = "current_thread")]
    async fn the_text_of_an_await_is_as_bounded_as_any_other_result() {
        let deps = storage_deps(Arc::new(InMemorySessionStore::new()));
        let limit = tools::limits::ToolLimits::default().max_model_visible_output_bytes as usize;
        let payload = deps
            .blobs
            .put_bytes(
                serde_json::to_vec(&json!({
                    "status": "succeeded", "promise": null, "exit_code": 0,
                    "stdout": "x".repeat(limit), "stderr": "",
                }))
                .unwrap(),
            )
            .await
            .unwrap();
        let materialized = materialize_await_result(
            &deps,
            temporal_workflow::AwaitMaterializationRequest {
                outcome: temporal_workflow::AwaitOutcome::Terminal,
                results: (1..=3)
                    .map(|number| temporal_workflow::AwaitPromiseResult {
                        promise_id: format!("promise_{number}"),
                        status: "resolved".to_owned(),
                        payload_ref: Some(payload.clone()),
                        error_ref: None,
                        command: Some("make".to_owned()),
                    })
                    .collect(),
            },
        )
        .await
        .expect("materialize");
        let visible = deps
            .blobs
            .read_bytes(&materialized.visible_ref.expect("text"))
            .await
            .unwrap();
        assert_eq!(visible.len(), limit + "\n[truncated]".len());
        assert!(String::from_utf8_lossy(&visible).starts_with("promise_1 `make`:"));
    }

    /// A detached promise's run input is built from this result, so what it shows and
    /// what it keeps out decide whether the session can generate afterwards.
    #[tokio::test(flavor = "current_thread")]
    async fn a_single_promise_result_carries_its_image_and_keeps_binary_bytes_out() {
        let deps = storage_deps(Arc::new(InMemorySessionStore::new()));
        let image = deps
            .blobs
            .put_bytes(vec![0x89, b'P', b'N', b'G'])
            .await
            .unwrap();
        let envelope = deps
            .blobs
            .put_bytes(
                serde_json::to_vec(&json!({
                    "status": "completed",
                    "attachments": [{"kind": "media", "data": {
                        "handle": harness::media::media_handle(&image),
                        "content_ref": image,
                        "media_type": "image/png",
                        "kind": "image",
                        "name": "chart.png",
                    }}],
                }))
                .unwrap(),
            )
            .await
            .unwrap();
        let binary = deps.blobs.put_bytes(vec![0xff, 0x00, 0xfe]).await.unwrap();
        let materialize = |payload_ref: BlobRef| {
            materialize_await_result(
                &deps,
                temporal_workflow::AwaitMaterializationRequest {
                    outcome: temporal_workflow::AwaitOutcome::Terminal,
                    results: vec![temporal_workflow::AwaitPromiseResult {
                        promise_id: "promise_1".to_owned(),
                        status: "resolved".to_owned(),
                        payload_ref: Some(payload_ref),
                        error_ref: None,
                        command: None,
                    }],
                },
            )
        };

        let with_image = materialize(envelope).await.unwrap();
        assert_eq!(with_image.additional_context.len(), 1);
        let media = &with_image.additional_context[0];
        assert_eq!(media.content.content_ref, image);
        assert_eq!(media.content.media_type.as_deref(), Some("image/png"));

        let with_binary = materialize(binary.clone()).await.unwrap();
        assert!(with_binary.additional_context.is_empty());
        let text = String::from_utf8(
            deps.blobs
                .read_bytes(&with_binary.result_ref)
                .await
                .unwrap(),
        )
        .expect("the result a later request lowers is text");
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["results"][0]["output"]["blob_ref"], binary.as_str());
    }

    async fn check_reply(
        blobs: Arc<InMemoryBlobStore>,
        resolution: harness::PromiseResolution,
        reply_schema_ref: Option<BlobRef>,
        text_reply: bool,
    ) -> Result<Option<String>, ActivityError> {
        let deps = StorageActivityDeps {
            configs: None,
            drafts: None,
            sessions: Arc::new(InMemorySessionStore::new()),
            blobs: blobs.clone(),
            blob_graph: None,
        };
        let validation = validate_workflow_tool_reply(
            &deps,
            temporal_workflow::WorkflowToolReplyValidationRequest {
                resolution,
                reply_schema_ref,
                text_reply,
            },
        )
        .await?;
        Ok(match validation {
            temporal_workflow::WorkflowToolReplyValidationResult::Valid => None,
            temporal_workflow::WorkflowToolReplyValidationResult::Invalid { error_ref } => {
                Some(String::from_utf8(blobs.read_bytes(&error_ref).await.unwrap()).unwrap())
            }
        })
    }

    fn resolved(payload_ref: BlobRef) -> harness::PromiseResolution {
        harness::PromiseResolution::Resolved {
            payload_ref: Some(payload_ref),
            summary: None,
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_reply_naming_a_missing_blob_is_that_replys_failure() {
        let blobs = Arc::new(InMemoryBlobStore::new());
        let schema = blobs
            .put_bytes(br#"{"type":"object"}"#.to_vec())
            .await
            .expect("schema");
        let missing = BlobRef::from_bytes(b"never stored");
        for reply_schema_ref in [None, Some(schema)] {
            let problem = check_reply(
                blobs.clone(),
                resolved(missing.clone()),
                reply_schema_ref,
                false,
            )
            .await
            .expect("the activity does not fail for it")
            .expect("invalid");
            assert_eq!(problem, format!("reply payload {missing} does not exist"));
        }
        let problem = check_reply(
            blobs,
            harness::PromiseResolution::Failed {
                error_ref: Some(missing.clone()),
                summary: None,
            },
            None,
            false,
        )
        .await
        .expect("the activity does not fail for it")
        .expect("invalid");
        assert_eq!(problem, format!("reply error {missing} does not exist"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_joined_reply_must_be_text_and_a_promise_reply_need_not_be() {
        let blobs = Arc::new(InMemoryBlobStore::new());
        let binary = blobs.put_bytes(vec![0xff, 0xfe, 0x00]).await.expect("put");
        let problem = check_reply(blobs.clone(), resolved(binary.clone()), None, true)
            .await
            .expect("the activity does not fail for it")
            .expect("invalid");
        assert!(problem.contains("is not text"), "{problem}");
        let failed = harness::PromiseResolution::Failed {
            error_ref: Some(binary.clone()),
            summary: None,
        };
        assert!(
            check_reply(blobs.clone(), failed, None, true)
                .await
                .unwrap()
                .is_some()
        );
        // An await reports opaque bytes by reference, so they are a fine promise reply.
        assert_eq!(
            check_reply(blobs.clone(), resolved(binary), None, false)
                .await
                .unwrap(),
            None
        );
        let text = blobs.put_bytes(b"plain".to_vec()).await.expect("put");
        assert_eq!(
            check_reply(blobs, resolved(text), None, true)
                .await
                .unwrap(),
            None
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_reply_schema_still_decides_a_readable_payload() {
        let blobs = Arc::new(InMemoryBlobStore::new());
        let schema = blobs
            .put_bytes(br#"{"type":"object"}"#.to_vec())
            .await
            .expect("schema");
        let object = blobs.put_bytes(br#"{"a":1}"#.to_vec()).await.expect("put");
        let number = blobs.put_bytes(b"1".to_vec()).await.expect("put");
        assert_eq!(
            check_reply(blobs.clone(), resolved(object), Some(schema.clone()), true)
                .await
                .unwrap(),
            None
        );
        let mismatch = check_reply(blobs.clone(), resolved(number), Some(schema.clone()), false)
            .await
            .unwrap()
            .expect("invalid");
        assert!(mismatch.contains("does not match"), "{mismatch}");
        let required = check_reply(
            blobs,
            harness::PromiseResolution::Resolved {
                payload_ref: None,
                summary: None,
            },
            Some(schema),
            false,
        )
        .await
        .unwrap()
        .expect("invalid");
        assert!(required.contains("is required"), "{required}");
    }

    /// A schema that cannot be read or compiled fails the reply. It never turns into
    /// an activity failure on the session's one loop.
    #[tokio::test(flavor = "current_thread")]
    async fn a_broken_reply_schema_fails_the_reply_and_not_the_activity() {
        let blobs = Arc::new(InMemoryBlobStore::new());
        let payload = blobs.put_bytes(br#"{"a":1}"#.to_vec()).await.expect("put");
        let not_json = blobs.put_bytes(b"not json".to_vec()).await.expect("put");
        for schema in [not_json, BlobRef::from_bytes(b"never stored")] {
            let problem = check_reply(
                blobs.clone(),
                resolved(payload.clone()),
                Some(schema),
                false,
            )
            .await
            .expect("the activity does not fail for it")
            .expect("invalid");
            assert!(problem.contains("reply schema"), "{problem}");
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_store_that_does_not_answer_is_waited_out() {
        struct Down;
        #[async_trait::async_trait]
        impl harness::storage::BlobStore for Down {
            async fn put_bytes(&self, _: Vec<u8>) -> Result<BlobRef, BlobStoreError> {
                Err(down())
            }
            async fn read_bytes(&self, _: &BlobRef) -> Result<Vec<u8>, BlobStoreError> {
                Err(down())
            }
            async fn has_blob(&self, _: &BlobRef) -> Result<bool, BlobStoreError> {
                Err(down())
            }
            async fn stat_blob(
                &self,
                _: &BlobRef,
            ) -> Result<harness::storage::BlobInfo, BlobStoreError> {
                Err(down())
            }
        }
        fn down() -> BlobStoreError {
            BlobStoreError::Store {
                message: "connection refused".to_owned(),
            }
        }
        let deps = StorageActivityDeps {
            configs: None,
            drafts: None,
            sessions: Arc::new(InMemorySessionStore::new()),
            blobs: Arc::new(Down),
            blob_graph: None,
        };
        let error = validate_workflow_tool_reply(
            &deps,
            temporal_workflow::WorkflowToolReplyValidationRequest {
                resolution: resolved(BlobRef::from_bytes(b"payload")),
                reply_schema_ref: None,
                text_reply: false,
            },
        )
        .await
        .expect_err("the store did not answer");
        let ActivityError::Application(failure) = error else {
            panic!("expected application failure");
        };
        assert!(!failure.is_non_retryable());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn await_materialization_embeds_json_text_and_opaque_roots_in_order() {
        let sessions = Arc::new(InMemorySessionStore::new());
        let blobs = Arc::new(InMemoryBlobStore::new());
        let json_ref = blobs
            .put_bytes(br#"{"answer":42}"#.to_vec())
            .await
            .expect("json root");
        let text_ref = blobs
            .put_bytes(b"delegated answer".to_vec())
            .await
            .expect("text root");
        let opaque_ref = blobs
            .put_bytes(vec![0xff, 0x00])
            .await
            .expect("opaque root");
        let deps = StorageActivityDeps {
            configs: None,
            drafts: None,
            sessions,
            blobs: blobs.clone(),
            blob_graph: None,
        };

        let definition = tools::concurrency::concurrency_tool_definitions(
            &tools::concurrency::ConcurrencyToolsetConfig::timer(),
        )
        .unwrap()
        .into_iter()
        .find(|definition| definition.name.as_str() == "await")
        .unwrap();
        let schema = jsonschema::validator_for(&definition.output_schema.unwrap()).unwrap();

        for (outcome, expected) in [
            (temporal_workflow::AwaitOutcome::Timeout, "timeout"),
            (temporal_workflow::AwaitOutcome::Interrupted, "interrupted"),
        ] {
            let materialized = materialize_await_result(
                &deps,
                temporal_workflow::AwaitMaterializationRequest {
                    outcome,
                    results: vec![
                        temporal_workflow::AwaitPromiseResult {
                            promise_id: "json".to_owned(),
                            status: "resolved".to_owned(),
                            payload_ref: Some(json_ref.clone()),
                            error_ref: None,
                            command: None,
                        },
                        temporal_workflow::AwaitPromiseResult {
                            promise_id: "text".to_owned(),
                            status: "failed".to_owned(),
                            payload_ref: None,
                            error_ref: Some(text_ref.clone()),
                            command: None,
                        },
                        temporal_workflow::AwaitPromiseResult {
                            promise_id: "opaque".to_owned(),
                            status: "resolved".to_owned(),
                            payload_ref: Some(opaque_ref.clone()),
                            error_ref: None,
                            command: None,
                        },
                        temporal_workflow::AwaitPromiseResult {
                            promise_id: "pending".to_owned(),
                            status: "pending".to_owned(),
                            payload_ref: None,
                            error_ref: None,
                            command: None,
                        },
                    ],
                },
            )
            .await
            .expect("materialize await");
            let value: serde_json::Value = serde_json::from_slice(
                &blobs
                    .read_bytes(&materialized.result_ref)
                    .await
                    .expect("aggregate bytes"),
            )
            .expect("aggregate JSON");

            schema
                .validate(&value)
                .expect("actual materialized await matches its advertised schema");
            let mut invalid = value.clone();
            invalid["results"] = json!("not an array");
            assert!(!schema.is_valid(&invalid));

            assert_eq!(value["outcome"], expected);
            assert_eq!(value["results"][0]["output"], json!({"answer": 42}));
            assert_eq!(value["results"][1]["error"], "delegated answer");
            assert_eq!(
                value["results"][2]["output"]["blob_ref"],
                opaque_ref.as_str()
            );
            assert_eq!(value["results"][2]["output"]["byte_len"], 2);
            assert!(value["results"][3].get("output").is_none());
            assert_eq!(value["results"][3]["status"], "pending");
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn append_events_returns_existing_entries_after_retry() {
        let store = Arc::new(InMemorySessionStore::new());
        let deps = storage_deps(store.clone());
        let session_id = create_test_session(store.as_ref()).await;
        let request = AppendEventsRequest {
            session_id: session_id.clone(),
            expected_head: None,
            events: vec![
                test_event(10, [("turn", "1")], "first"),
                test_event(11, [("turn", "1")], "second"),
            ],
        };

        let first = append_events(&deps, request.clone())
            .await
            .expect("append first batch");
        let retried = append_events(&deps, request)
            .await
            .expect("confirm retried batch");

        assert_eq!(retried, first);
        let page = read_all(store.as_ref(), &session_id).await;
        assert_eq!(page.entries, first.entries);
    }

    /// The model reads a note through its blob, so the blob is there before the entry
    /// that refers to it.
    #[tokio::test(flavor = "current_thread")]
    async fn an_append_stores_the_texts_that_the_harness_wrote_itself() {
        use harness::{
            ContentRef, ContextEntry, ContextEntryId, ContextEntryKind, ContextEntrySource,
            ContextEvent, ContextMessageRole, CoreAgentEvent,
        };
        let deps = storage_deps(Arc::new(InMemorySessionStore::new()));
        // Nobody knows the session, so only what comes before its append happens.
        let session_id = SessionId::new("never-created");
        let entry = |number: u64, label: &str, text: &str| ContextEntry {
            origin: None,
            entry_id: ContextEntryId::new(number),
            key: None,
            kind: ContextEntryKind::Message {
                role: ContextMessageRole::User,
            },
            source: ContextEntrySource::Runtime {
                label: label.to_owned(),
            },
            content: ContentRef {
                content_ref: harness::BlobRef::from_bytes(text.as_bytes()),
                media_type: None,
                provider_kind: None,
            },
            preview: Some(text.to_owned()),
            provenance_ref: None,
            token_estimate: None,
            supersedes: None,
        };
        let note = "[Stopped because the run that started it ended: promise_1 `make`]";
        let other = "a preview of something that was stored earlier";
        let event = harness::CoreAgentCodec
            .encode_uncommitted(&harness::UncommittedCoreAgentEvent {
                observed_at_ms: 1,
                joins: Default::default(),
                event: CoreAgentEvent::Context(ContextEvent::entries_applied(
                    0,
                    vec![
                        entry(1, harness::RUNNING_COMMAND_NOTE_SOURCE, note),
                        entry(2, "something else", other),
                    ],
                )),
            })
            .unwrap();

        append_events(
            &deps,
            AppendEventsRequest {
                session_id,
                expected_head: None,
                events: vec![event],
            },
        )
        .await
        .expect_err("there is no such session");

        let stored = harness::BlobRef::from_bytes(note.as_bytes());
        assert_eq!(deps.blobs.read_text(&stored).await.unwrap(), note);
        let unknown = harness::BlobRef::from_bytes(other.as_bytes());
        assert!(!deps.blobs.has_blob(&unknown).await.unwrap());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn external_item_retry_confirms_the_original_item_and_its_content() {
        let store = Arc::new(InMemorySessionStore::new());
        let deps = storage_deps(store.clone());
        let session_id = SessionId::new("external-import-retry");
        store
            .create_session_with_engine(
                CreateSession {
                    session_id: session_id.clone(),
                    display_name_source: None,
                    display_name: None,
                    metadata: Default::default(),
                    origin: None,
                    delete_after_close_ms: None,
                    created_at_ms: 1,
                },
                harness::storage::SessionEngine::External,
            )
            .await
            .unwrap();
        let text_ref = deps
            .blobs
            .put_bytes(b"assistant reply".to_vec())
            .await
            .unwrap();
        let request = |item_id: &str, text_ref| AppendEventsRequest {
            session_id: session_id.clone(),
            expected_head: None,
            events: vec![
                harness::external::ExternalEvent::TranscriptItemCommitted {
                    run_id: 1,
                    instance_id: "instance".into(),
                    item: harness::external::ExternalTranscriptItem {
                        duration_ms: None,
                        item_id: item_id.into(),
                        kind: harness::external::ExternalItemKind::Assistant,
                        text_ref: Some(text_ref),
                        native_ref: None,
                        call_item_id: None,
                        native_id: None,
                        title: None,
                        status: None,
                        display: None,
                    },
                }
                .uncommitted(5)
                .unwrap(),
            ],
        };
        let first = request("item-1", text_ref.clone());
        let committed = store
            .append(AppendSessionEvents {
                session_id: session_id.clone(),
                expected_head: None,
                events: first.events.clone(),
            })
            .await
            .unwrap();
        assert_eq!(append_events(&deps, first).await.unwrap(), committed);
        for conflict in [
            request("item-2", text_ref),
            request("item-1", harness::BlobRef::from_bytes(b"different reply")),
        ] {
            assert_expected_head_mismatch(append_events(&deps, conflict).await.unwrap_err());
        }
        assert_eq!(
            read_all(store.as_ref(), &session_id).await.entries,
            committed.entries
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn preparation_batch_retry_after_lost_commit_response_preserves_all_changes_once() {
        use harness::{
            ContextEntryInput, ContextEntryKey, ContextEntryKind, CoreAgentAction,
            CoreAgentCommand, CoreAgentDrive, CoreAgentState, EventSeq,
        };
        let store = Arc::new(InMemorySessionStore::new());
        let deps = storage_deps(store.clone());
        let session_id = create_test_session(store.as_ref()).await;
        let mut config = harness::SessionConfig::new(harness::ModelSelection {
            api_kind: harness::ProviderApiKind::OpenAiResponses,
            provider_id: "openai".into(),
            model: "test-model".into(),
        });
        let open = CoreAgentCommand::OpenSession {
            config: config.clone(),
            origin: Default::default(),
        };
        config.options.max_output_tokens = Some(5);
        let mut staged = CoreAgentDrive::from_replayed(session_id.clone(), CoreAgentState::new());
        let mut events = Vec::new();
        for command in [
            open,
            CoreAgentCommand::ReplaceSessionConfig {
                expected_revision: Some(0),
                config,
                origin: Default::default(),
            },
            CoreAgentCommand::ReplaceContextPrefix {
                expected_revision: None,
                key_prefix: ContextEntryKey::new("instructions"),
                entries: BTreeMap::from([(
                    ContextEntryKey::new("instructions.050.profile"),
                    ContextEntryInput {
                        kind: ContextEntryKind::Instructions,
                        content: harness::ContentRef::text(BlobRef::from_bytes(
                            b"prepared profile",
                        )),
                        preview: None,
                        origin: None,
                        provenance_ref: None,
                        token_estimate: None,
                    },
                )]),
            },
        ] {
            let CoreAgentAction::AppendEvents { events: next, .. } =
                staged.admit_command(command, 10).unwrap()
            else {
                panic!("fixture command must produce events");
            };
            let start = events.len() as u64;
            let entries = next
                .iter()
                .enumerate()
                .map(|(index, event)| StoredSessionEntry {
                    position: SessionPosition {
                        seq: EventSeq::new(start + index as u64 + 1),
                    },
                    observed_at_ms: event.observed_at_ms,
                    joins: event.joins.clone(),
                    event: event.event.clone(),
                })
                .collect();
            staged.resume_appended(entries).unwrap();
            events.extend(next);
        }
        let request = AppendEventsRequest {
            session_id: session_id.clone(),
            expected_head: None,
            events,
        };
        // The database committed, but the activity completion was lost.
        let committed = store
            .append(AppendSessionEvents {
                session_id: session_id.clone(),
                expected_head: None,
                events: request.events.clone(),
            })
            .await
            .unwrap();
        let retry = append_events(&deps, request.clone()).await.unwrap();
        assert_eq!(retry, committed);
        assert_eq!(append_events(&deps, request).await.unwrap(), committed);
        let durable = read_all(store.as_ref(), &session_id).await;
        assert_eq!(durable.entries, committed.entries);
        let mut replay = CoreAgentDrive::from_replayed(session_id, CoreAgentState::new());
        replay.resume_appended(durable.entries).unwrap();
        assert_eq!(replay.state(), staged.state());
        assert_eq!(replay.state().lifecycle.config_revision, 1);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn duplicate_tool_result_append_does_not_duplicate_invocations() {
        use harness::{
            ContextEntryInput, ContextEntryKind, ContextMessageRole, CoreAgentCommand,
            DeclaredSessionWorkflowTools, FunctionToolSpec, RunConfig, RunRequestCommand,
            RunRequestSource, ToolKind, ToolParallelism, ToolSpec, WorkflowEndpointRef,
            WorkflowToolDeclaration, WorkflowToolDefinition, WorkflowToolId,
        };
        use test_support::{DriveCommand, RunnerStores, SessionRunner};
        use uuid::Uuid;

        let notify_declaration = |definition, receiver| {
            WorkflowToolDeclaration::new(
                definition,
                harness::WorkflowToolTarget::Bound {
                    receiver,
                    dispatch: harness::BoundWorkflowToolDispatch::Pull,
                },
                harness::WorkflowToolCompletion::Accepted,
            )
        };

        let store = Arc::new(InMemorySessionStore::new());
        let session_id = create_test_session(store.as_ref()).await;
        let universe_id = Uuid::from_u128(1);
        let controller_receiver = WorkflowEndpointRef {
            workflow_id: "work-controller".to_owned(),
            workflow_kind: "agent_work".to_owned(),
        };
        let approval_receiver = WorkflowEndpointRef {
            workflow_id: "approval-plugin".to_owned(),
            workflow_kind: "approval".to_owned(),
        };
        let declaration = DeclaredSessionWorkflowTools::v1(
            Some(controller_receiver.clone()),
            vec![
                notify_declaration(
                    WorkflowToolDefinition {
                        workflow_tool_id: WorkflowToolId::new("work-report"),
                        schema_revision: 1,
                        semantic_type: "lightspeed.work.report.v1".to_owned(),
                        tool: ToolSpec {
                            id: ToolId::new("work_report"),
                            execution: Default::default(),
                            kind: ToolKind::Function(FunctionToolSpec {
                                description_ref: None,
                                input_schema_ref: BlobRef::from_bytes(b"work-report-schema"),
                                output_schema_ref: None,
                                strict: Some(true),
                                provider_options_ref: None,
                            }),
                            parallelism: ToolParallelism::ParallelSafe,
                        },
                    },
                    controller_receiver.clone(),
                ),
                notify_declaration(
                    WorkflowToolDefinition {
                        workflow_tool_id: WorkflowToolId::new("approval-request"),
                        schema_revision: 1,
                        semantic_type: "lightspeed.approval.request.v1".to_owned(),
                        tool: ToolSpec {
                            id: ToolId::new("request_approval"),
                            execution: Default::default(),
                            kind: ToolKind::Function(FunctionToolSpec {
                                description_ref: None,
                                input_schema_ref: BlobRef::from_bytes(b"approval-schema"),
                                output_schema_ref: None,
                                strict: Some(true),
                                provider_options_ref: None,
                            }),
                            parallelism: ToolParallelism::ParallelSafe,
                        },
                    },
                    approval_receiver.clone(),
                ),
            ],
        );
        let admitted = declaration
            .admit(universe_id)
            .expect("admit independently addressed workflow tools");
        let blobs: Arc<dyn BlobStore> = Arc::new(InMemoryBlobStore::new());
        let sessions: Arc<dyn SessionStore> = store.clone();
        let runner = SessionRunner::new(
            RunnerStores::new(sessions, blobs),
            Arc::new(WorkflowToolLlm {
                generations: AtomicUsize::new(0),
                tool_calls: vec![
                    ObservedToolCall {
                        call_id: harness::ToolCallId::new("report-call"),
                        target: Some(ToolId::new("work_report").into()),
                        tool_name: ToolName::new("work_report"),
                        provider_kind: None,
                        arguments_ref: BlobRef::from_bytes(b"{\"outcome\":\"complete\"}"),
                        native_call_ref: None,
                    },
                    ObservedToolCall {
                        call_id: harness::ToolCallId::new("approval-call"),
                        target: Some(ToolId::new("request_approval").into()),
                        tool_name: ToolName::new("request_approval"),
                        provider_kind: None,
                        arguments_ref: BlobRef::from_bytes(b"{\"reason\":\"ship it\"}"),
                        native_call_ref: None,
                    },
                ],
            }),
        )
        .with_tools(Arc::new(WorkflowToolTools {
            universe_id,
            bindings: admitted
                .bindings
                .iter()
                .map(|binding| (binding.definition.tool.id.clone(), binding.clone()))
                .collect(),
        }));

        runner
            .drive_command(DriveCommand {
                session_id: session_id.clone(),
                observed_at_ms: 10,
                command: CoreAgentCommand::OpenDeclaredSession {
                    config: volume_session_config(),
                    origin: Default::default(),
                    session_universe_id: universe_id,
                    workflow_tools: declaration,
                },
                max_steps: None,
            })
            .await
            .expect("open declared session");
        runner
            .drive_command(DriveCommand {
                session_id: session_id.clone(),
                observed_at_ms: 11,
                command: CoreAgentCommand::ReplaceTools {
                    expected_revision: Some(0),
                    tools: admitted
                        .bindings
                        .iter()
                        .map(|binding| {
                            (
                                binding.definition.tool.id.clone(),
                                binding.definition.tool.clone(),
                            )
                        })
                        .collect(),
                },
                max_steps: None,
            })
            .await
            .expect("install workflow-tool tool");
        let completed = runner
            .drive_command(DriveCommand {
                session_id: session_id.clone(),
                observed_at_ms: 12,
                command: CoreAgentCommand::RequestRun(RunRequestCommand {
                    requested_by: None,
                    notify_on_terminal: Vec::new(),
                    submission_id: None,
                    source: RunRequestSource::Input {
                        input: vec![ContextEntryInput {
                            kind: ContextEntryKind::Message {
                                role: ContextMessageRole::User,
                            },
                            content: harness::ContentRef {
                                content_ref: BlobRef::from_bytes(b"complete the work"),
                                media_type: None,
                                provider_kind: None,
                            },
                            preview: None,
                            origin: None,
                            provenance_ref: None,
                            token_estimate: None,
                        }],
                    },
                    run_config: RunConfig::default(),
                    model_facts: Default::default(),
                    prepare_at_start: false,
                }),
                max_steps: None,
            })
            .await
            .expect("complete run with workflow-tool invocation");
        // Neither takes a reply, so both left reduced state with their batch. The log
        // below holds them.
        assert!(completed.state.workflow_tools.bound_invocations.is_empty());

        // Re-submit the exact committed tool-result append as an activity
        // retry. The activity must return the existing entries rather than
        // append a second copy of either invocation.
        let durable_entries = read_all_session_events(store.as_ref(), &session_id)
            .await
            .expect("read durable run log");
        let tool_result_indices = durable_entries
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| {
                matches!(
                    entry.event.kind.as_str(),
                    harness::event_kind::TOOL_CALL_COMPLETED
                        | harness::event_kind::WORKFLOW_TOOL_INVOKED
                )
                .then_some(index)
            })
            .collect::<Vec<_>>();
        assert_eq!(tool_result_indices.len(), 4);
        let first_tool_result = tool_result_indices[0];
        let last_tool_result = *tool_result_indices.last().expect("tool result events");
        assert_eq!(
            tool_result_indices,
            (first_tool_result..=last_tool_result).collect::<Vec<_>>(),
            "the two successful calls and invocations must be one atomic append"
        );
        let expected_head = first_tool_result
            .checked_sub(1)
            .map(|index| durable_entries[index].position.clone());
        let retried_events = durable_entries[first_tool_result..=last_tool_result]
            .iter()
            .map(|entry| UncommittedStoredEvent {
                observed_at_ms: entry.observed_at_ms,
                joins: entry.joins.clone(),
                event: entry.event.clone(),
            })
            .collect::<Vec<_>>();

        // A fresh dependency bundle represents a restarted worker process.
        let deps = storage_deps(store.clone());
        let retried = append_events(
            &deps,
            AppendEventsRequest {
                session_id: session_id.clone(),
                expected_head,
                events: retried_events,
            },
        )
        .await
        .expect("confirm duplicate tool-result append");
        assert_eq!(
            retried.entries,
            durable_entries[first_tool_result..=last_tool_result]
        );

        let after_retry = read_all_session_events(store.as_ref(), &session_id)
            .await
            .expect("read log after retry");
        assert_eq!(
            after_retry
                .iter()
                .filter(|entry| { entry.event.kind == harness::event_kind::WORKFLOW_TOOL_INVOKED })
                .count(),
            2,
            "duplicate tool-result admission must not duplicate invocations"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn append_events_preserves_payload_conflict() {
        let store = Arc::new(InMemorySessionStore::new());
        let deps = storage_deps(store.clone());
        let session_id = create_test_session(store.as_ref()).await;
        let first = AppendEventsRequest {
            session_id: session_id.clone(),
            expected_head: None,
            events: vec![test_event(10, [("turn", "1")], "first")],
        };
        append_events(&deps, first)
            .await
            .expect("append first batch");

        let error = append_events(
            &deps,
            AppendEventsRequest {
                session_id,
                expected_head: None,
                events: vec![test_event(10, [("turn", "1")], "different")],
            },
        )
        .await
        .expect_err("different payload remains a conflict");

        assert_expected_head_mismatch(error);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn append_events_preserves_observed_time_and_join_conflict() {
        let store = Arc::new(InMemorySessionStore::new());
        let deps = storage_deps(store.clone());
        let session_id = create_test_session(store.as_ref()).await;
        let first = AppendEventsRequest {
            session_id: session_id.clone(),
            expected_head: None,
            events: vec![test_event(10, [("turn", "1")], "same")],
        };
        append_events(&deps, first)
            .await
            .expect("append first batch");

        let error = append_events(
            &deps,
            AppendEventsRequest {
                session_id,
                expected_head: None,
                events: vec![test_event(11, [("turn", "2")], "same")],
            },
        )
        .await
        .expect_err("different observed time and joins remain a conflict");

        assert_expected_head_mismatch(error);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn append_events_keeps_empty_append_as_noop() {
        let store = Arc::new(InMemorySessionStore::new());
        let deps = storage_deps(store.clone());
        let session_id = create_test_session(store.as_ref()).await;

        let result = append_events(
            &deps,
            AppendEventsRequest {
                session_id: session_id.clone(),
                expected_head: None,
                events: Vec::new(),
            },
        )
        .await
        .expect("empty append");

        assert!(result.entries.is_empty());
        assert!(
            read_all(store.as_ref(), &session_id)
                .await
                .entries
                .is_empty()
        );
    }

    fn assert_expected_head_mismatch(error: ActivityError) {
        let ActivityError::Application(failure) = error else {
            panic!("expected application failure");
        };
        // A conflict the log cannot confirm as this very append never clears on retry.
        assert!(failure.is_non_retryable());
        assert!(matches!(
            failure.source_error().downcast_ref::<SessionStoreError>(),
            Some(SessionStoreError::ExpectedHeadMismatch { .. })
        ));
    }
}
