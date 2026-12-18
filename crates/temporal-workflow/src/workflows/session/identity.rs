//! Sample session identity exactly at the durable run boundary. A restored
//! active run already has its snapshot, including an unprepared detached run.
use super::*;
use crate::RefreshSessionIdentityRequest;
use harness::{SESSION_IDENTITY_CONTEXT_KEY, storage::UncommittedStoredEvent};
use preparation_candidate::PreparationCandidate;

pub(super) fn starts_run(events: &[UncommittedStoredEvent]) -> bool {
    events
        .iter()
        .any(|event| event.event.kind == harness::event_kind::RUN_STARTED)
}

// Temporal memoizes even a missing patch for the execution. A legacy start
// must skip this activity without disabling it for the first new start.
// Once enabled, replay reaches the same marker and no more markers are needed.
pub(super) fn enabled(
    ctx: &WorkflowContext<AgentSessionWorkflow>,
    head: Option<&SessionPosition>,
) -> bool {
    if ctx.state(|state| state.identity_refresh_enabled) {
        return true;
    }
    let seq = head.map_or(0, |head| head.seq.as_u64());
    if !ctx.patched(&format!("native-session-identity-v1-{seq}")) {
        return false;
    }
    ctx.state_mut(|state| state.identity_refresh_enabled = true);
    true
}

pub(super) fn request(drive: &CoreAgentDrive) -> RefreshSessionIdentityRequest {
    let key = ContextEntryKey::new(SESSION_IDENTITY_CONTEXT_KEY);
    RefreshSessionIdentityRequest {
        session_id: drive.session_id().clone(),
        current: harness::current_context_entry(drive.state(), &key)
            .filter(|entry| matches!(entry.kind, ContextEntryKind::Catalog { .. }))
            .map(harness::context_entry_input_from_active),
    }
}

pub(super) fn prepare_start(
    drive: &CoreAgentDrive,
    events: Vec<UncommittedStoredEvent>,
    publication: Option<CoreAgentCommand>,
    now: u64,
) -> Result<AppendEventsRequest, api::AgentApiError> {
    let Some(command) = publication else {
        return Ok(AppendEventsRequest {
            session_id: drive.session_id().clone(),
            expected_head: drive.head().cloned(),
            events,
        });
    };
    if !matches!(&command, CoreAgentCommand::UpsertContext { key, entry, .. }
        if key.as_str() == SESSION_IDENTITY_CONTEXT_KEY
            && matches!(entry.kind, ContextEntryKind::Catalog { .. }))
    {
        return Err(api::AgentApiError::internal(
            "invalid session identity publication",
        ));
    }
    let mut candidate = PreparationCandidate::new(drive);
    candidate.stage(events)?;
    candidate.push(command, now)?;
    candidate.finish(drive)
}

pub(super) fn failed_start(
    drive: &CoreAgentDrive,
    events: Vec<UncommittedStoredEvent>,
    message_ref: BlobRef,
    now: u64,
) -> anyhow::Result<AppendEventsRequest> {
    let mut candidate = PreparationCandidate::new(drive);
    candidate.stage(events)?;
    let run_id = candidate
        .state()
        .runs
        .active
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("missing staged run start"))?
        .run_id;
    candidate.push(
        CoreAgentCommand::FailRun {
            run_id,
            message_ref,
        },
        now,
    )?;
    Ok(candidate.finish(drive)?)
}

pub(super) async fn start(
    ctx: &mut WorkflowContext<AgentSessionWorkflow>,
    drive: &mut CoreAgentDrive,
    events: Vec<UncommittedStoredEvent>,
) -> anyhow::Result<()> {
    // Keep the planned head fixed across this bounded read. Incoming controls
    // drain on the next drive pass, before input preparation or generation.
    let result = ctx
        .execute_activity(
            WorkflowActivities::refresh_session_identity,
            request(drive),
            preparation::activity_options(),
        )
        .await
        .map_err(|error| errors::activity_failure_message(&error))
        .and_then(|command| {
            prepare_start(drive, events.clone(), command, workflow_time_ms(ctx))
                .map_err(|error| error.message)
        });
    let batch = match result {
        Ok(batch) => batch,
        Err(error) => {
            // Record the failed start atomically too. Retrying the same queued
            // run or resuming it with a stale snapshot would both be wrong.
            let message = format!("could not refresh session identity: {error}");
            let message_ref = activity_calls::put_refusal_blob(ctx, &message).await;
            record_warning(ctx, message);
            failed_start(drive, events, message_ref, workflow_time_ms(ctx))?
        }
    };
    drive::append_events(ctx, drive, batch.expected_head, batch.events).await?;
    Ok(())
}
