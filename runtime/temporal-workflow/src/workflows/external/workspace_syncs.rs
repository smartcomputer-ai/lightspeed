//! Before the end of a run is stored, what its agent changed in connected workspaces
//! goes there, as at the end of an ordinary run. The wait is short, and a sync that
//! fails or takes longer never fails the run: it goes on by itself.

use super::*;
use crate::{SyncWorkspacesActivityRequest, sync_workspaces_activity_options};
use harness::CoreAgentCommand;
use std::collections::BTreeSet;

/// A run may have ended before there was such a wait. Its history has no marker and
/// must not get the activity, without turning it off for the runs that follow.
fn enabled(ctx: &Context, run_id: u64) -> bool {
    if ctx.state(|w| w.workspace_syncs_enabled) {
        return true;
    }
    if !ctx.patched(&format!("external-run-end-workspace-sync-v1-{run_id}")) {
        return false;
    }
    ctx.state_mut(|w| w.workspace_syncs_enabled = true);
    true
}

/// Wait until the workspaces have what run `run_id` changed on its machine.
pub(super) async fn before_run_end(ctx: &Context, args: &ExternalSessionArgs, run_id: u64) {
    if !enabled(ctx, run_id) {
        return;
    }
    let sync = ctx.execute_activity(
        WorkflowActivities::sync_workspaces,
        SyncWorkspacesActivityRequest {
            session_id: args.session_id.clone(),
            environment_ids: BTreeSet::from([args.environment_id.to_string()]),
        },
        sync_workspaces_activity_options(),
    );
    // Whoever stops the run now does not want to wait. The admission that ends the run
    // is still in the inbox, and does not count.
    let seen = ctx.state(|w| w.inbox.len());
    let stopped = ctx.wait_for_state(move |w| {
        w.inbox
            .iter()
            .skip(seen)
            .any(|admission| stops(&admission.command, run_id))
    });
    pin_mut!(sync, stopped);
    let finished = select_biased! {
        // The worker logs what it could not wait for.
        _ = sync.as_mut().fuse() => true,
        _ = stopped => false,
    };
    if !finished {
        CancellableFuture::cancel(sync.as_ref().get_ref());
        let _ = sync.as_mut().await;
    }
}

fn stops(command: &CoreAgentCommand, run: u64) -> bool {
    match command {
        CoreAgentCommand::CancelRun { run_id, .. }
        | CoreAgentCommand::ForceCancelRun { run_id } => run_id.as_u64() == run,
        CoreAgentCommand::CloseSession { force } => *force,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harness::RunId;

    #[test]
    fn only_a_stop_of_this_run_ends_the_wait() {
        let cancel = |run| CoreAgentCommand::CancelRun {
            run_id: RunId::new(run),
            requested_by: None,
        };
        assert!(stops(&cancel(3), 3));
        assert!(!stops(&cancel(4), 3));
        let force = CoreAgentCommand::ForceCancelRun {
            run_id: RunId::new(3),
        };
        assert!(stops(&force, 3));
        assert!(stops(&CoreAgentCommand::CloseSession { force: true }, 3));
        assert!(!stops(&CoreAgentCommand::CloseSession { force: false }, 3));
    }
}
