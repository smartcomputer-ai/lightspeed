//! Only a key and a fixed-size receipt cross the activity boundary. The original
//! input (including potentially large tool context) stays in the session log.
use harness::{CoreAgentEvent, RunEvent, RunId, RunRequestCommand, SessionId, SubmissionId};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NativeSubmissionRequest {
    pub session_id: SessionId,
    pub submission_id: SubmissionId,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum NativeSubmissionReceipt {
    Run { run_id: RunId, digest: String },
    Steering { run_id: RunId, digest: String },
}

fn digest(value: impl Serialize) -> String {
    hex::encode(Sha256::digest(
        serde_json::to_vec(&value).expect("serializable admission"),
    ))
}

impl NativeSubmissionReceipt {
    pub fn from_event(event: &CoreAgentEvent) -> Option<Self> {
        match event {
            CoreAgentEvent::Run(RunEvent::Accepted(run)) => Some(Self::Run {
                run_id: run.run_id,
                digest: match &run.source {
                    harness::RunSource::Input { input } => {
                        digest((input, &run.run_config, &run.notify_on_terminal))
                    }
                    // A deferred result is not an ordinary submission with empty input.
                    harness::RunSource::DetachedPromise { .. } => {
                        digest((&run.source, &run.run_config, &run.notify_on_terminal))
                    }
                },
            }),
            CoreAgentEvent::Run(RunEvent::SteeringAccepted { run_id, input, .. }) => {
                Some(Self::Steering {
                    run_id: *run_id,
                    digest: digest(input),
                })
            }
            _ => None,
        }
    }

    pub fn matches_run(&self, request: &RunRequestCommand) -> Option<RunId> {
        match self {
            Self::Run {
                run_id,
                digest: accepted,
            } if *accepted
                == digest((
                    request.source.input(),
                    &request.run_config,
                    &request.notify_on_terminal,
                )) =>
            {
                Some(*run_id)
            }
            _ => None,
        }
    }

    pub(crate) fn matches_steering(
        &self,
        target: RunId,
        input: &[harness::ContextEntryInput],
    ) -> bool {
        matches!(self, Self::Steering { run_id, digest: accepted }
            if *run_id == target && *accepted == digest(input))
    }
}

/// A session with no pruning and all steering batches still in its active
/// run has a complete in-memory index. Once a run ends its steering is gone.
pub fn native_history_needed(state: &harness::CoreAgentState) -> bool {
    state.runs.pruned_through.is_some()
        || state.id_cursors.last_steering_id
            > state
                .runs
                .active
                .as_ref()
                .map_or(0, |run| run.steering.len() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use harness::{
        AcceptedRunEvent, RunRequestSource, RunSource, RunTerminalNotifyIntent, SteeringId,
    };

    #[test]
    fn native_receipt_matches_the_original_request_only() {
        let run_id = RunId::new(22);
        let id = SubmissionId::new("submission");
        let mut request = RunRequestCommand {
            submission_id: Some(id.clone()),
            notify_on_terminal: vec![RunTerminalNotifyIntent {
                token: "original".into(),
                holder_workflow_id: "owner".into(),
            }],
            source: RunRequestSource::Input { input: vec![] },
            run_config: Default::default(),
            model_facts: Default::default(),
            prepare_at_start: false,
            requested_by: None,
        };
        let mut run = AcceptedRunEvent {
            run_id,
            submission_id: Some(id.clone()),
            notify_on_terminal: request.notify_on_terminal.clone(),
            source: RunSource::Input { input: vec![] },
            config_revision: 15,
            run_config: request.run_config.clone(),
            model_facts: Default::default(),
            prepare_at_start: false,
            requested_by: None,
        };
        let mut detached = run.clone();
        detached.source = RunSource::DetachedPromise {
            promise_id: harness::PromiseId::from_number(1),
            status: harness::PromiseStatus::Resolved,
            payload_ref: None,
            error_ref: None,
        };
        let detached_receipt =
            NativeSubmissionReceipt::from_event(&CoreAgentEvent::Run(RunEvent::Accepted(detached)))
                .unwrap();
        assert_eq!(detached_receipt.matches_run(&request), None);
        run.model_facts.input_limit_tokens = Some(4096);
        let receipt =
            NativeSubmissionReceipt::from_event(&CoreAgentEvent::Run(RunEvent::Accepted(run)))
                .unwrap();
        assert_eq!(receipt.matches_run(&request), Some(run_id));
        assert!(!receipt.matches_steering(run_id, &[]));
        request.run_config.max_turns = Some(2);
        assert_eq!(receipt.matches_run(&request), None);
        request.run_config = Default::default();
        request.notify_on_terminal[0].token = "changed".into();
        assert_eq!(receipt.matches_run(&request), None);
        let steering =
            NativeSubmissionReceipt::from_event(&CoreAgentEvent::Run(RunEvent::SteeringAccepted {
                run_id,
                steering_id: SteeringId::new(1),
                submission_id: id,
                input: vec![],
                requested_by: None,
            }))
            .unwrap();
        assert!(steering.matches_steering(run_id, &[]));
        assert!(!steering.matches_steering(RunId::new(23), &[]));
        assert_eq!(steering.matches_run(&request), None);
    }

    #[test]
    fn native_receipt_lookup_is_cold_until_state_loses_history() {
        let mut state = harness::CoreAgentState::new();
        assert!(!native_history_needed(&state));
        state.runs.pruned_through = Some(RunId::new(1));
        assert!(native_history_needed(&state));
        state.runs.pruned_through = None;
        state.id_cursors.last_steering_id = 1;
        assert!(native_history_needed(&state));
    }
}
