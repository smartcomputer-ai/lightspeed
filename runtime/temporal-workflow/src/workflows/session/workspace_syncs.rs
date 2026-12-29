//! Before the end of a run is stored, what it changed in connected workspaces goes
//! there, so whoever waits for the run finds its results.
//!
//! The machine of the session is asked, and one without connected workspaces, or that is
//! away, has nothing to say. The wait is short, and a sync that fails or takes longer never
//! fails the run: it goes on by itself.

use super::*;
use crate::{SyncWorkspacesActivityRequest, sync_workspaces_activity_options};
use harness::storage::UncommittedStoredEvent;

fn machine(state: &CoreAgentState) -> BTreeSet<String> {
    state
        .environment()
        .map(|(environment, _)| environment.environment_id.clone())
        .into_iter()
        .collect()
}

fn ends_run(events: &[UncommittedStoredEvent]) -> bool {
    events.iter().any(|event| {
        event.event.kind == harness::event_kind::RUN_COMPLETED
            || event.event.kind == harness::event_kind::RUN_FAILED
    })
}

/// A run may have ended before there was such a wait. Its history has no marker and
/// must not get the activity, without turning it off for the runs that follow.
fn enabled(ctx: &WorkflowContext<AgentSessionWorkflow>, head: Option<&SessionPosition>) -> bool {
    if ctx.state(|state| state.workspace_syncs_enabled) {
        return true;
    }
    let seq = head.map_or(0, |head| head.seq.as_u64());
    if !ctx.patched(&format!("run-end-workspace-sync-v1-{seq}")) {
        return false;
    }
    ctx.state_mut(|state| state.workspace_syncs_enabled = true);
    true
}

/// The end of a run has to be an append of its own. The answer of the model is stored
/// before it, so nobody waits for that.
pub(super) fn holds_run_end(
    ctx: &WorkflowContext<AgentSessionWorkflow>,
    drive: &CoreAgentDrive,
) -> impl Fn(&[UncommittedStoredEvent]) -> bool + use<> {
    let holds = !machine(drive.state()).is_empty() && enabled(ctx, drive.head());
    move |next| holds && ends_run(next)
}

/// Wait for the machine of the session, if `events` end the run. True if it did
/// wait: something else may have happened to the run since, so it is planned again.
pub(super) async fn before_run_end(
    ctx: &mut WorkflowContext<AgentSessionWorkflow>,
    drive: &mut CoreAgentDrive,
    events: &[UncommittedStoredEvent],
) -> anyhow::Result<bool> {
    let environment_ids = machine(drive.state());
    if !ends_run(events)
        || environment_ids.is_empty()
        || !enabled(ctx, drive.head())
        || ctx.state(|state| state.workspaces_saved_at.as_ref() == drive.head())
    {
        return Ok(false);
    }
    let Some(run_id) = drive.state().runs.active.as_ref().map(|run| run.run_id) else {
        return Ok(false);
    };
    let activity_ctx = ctx.clone();
    let sync = activity_ctx.execute_activity(
        WorkflowActivities::sync_workspaces,
        SyncWorkspacesActivityRequest {
            session_id: drive.session_id().clone(),
            environment_ids,
        },
        sync_workspaces_activity_options(),
    );
    // The worker logs what it could not wait for.
    let _ = control::race_activity_with_admissions(ctx, drive, sync, |state| {
        state
            .runs
            .active
            .as_ref()
            .is_some_and(|run| run.run_id == run_id && run.status == RunStatus::Running)
    })
    .await?;
    // If the run goes on after all, it waits again at its end.
    let saved_at = drive.head().cloned();
    ctx.state_mut(|state| state.workspaces_saved_at = saved_at);
    Ok(true)
}
