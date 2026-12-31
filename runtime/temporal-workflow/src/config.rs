use std::time::Duration;

use harness::{RunConfig, ToolExecutionClass, ToolExecutionSpec};
use temporalio_common::protos::temporal::api::common::v1::RetryPolicy;
use temporalio_sdk::{ActivityCancellationType, ActivityCloseTimeouts, ActivityOptions};

/// Task queue of the `sessions` worker role.
pub const DEFAULT_TASK_QUEUE: &str = "lightspeed-sessions";
pub const DEFAULT_TEMPORAL_TARGET: &str = "localhost:7233";
pub const DEFAULT_TEMPORAL_NAMESPACE: &str = "default";
pub const DEFAULT_CONTINUE_AS_NEW_HISTORY_THRESHOLD: u32 = 10_000;
pub const DEFAULT_ACTIVITY_START_TO_CLOSE_TIMEOUT: Duration = Duration::from_secs(360);

/// Conservative ceiling on the serialized compact bootstrap result (replayed
/// `CoreAgentState` plus small indices). Temporal's default activity-result
/// payload limit is 2 MiB; we guard well below it so a near-limit reduced state
/// fails with a typed `SessionBootstrapPayloadTooLarge` error before Temporal
/// rejects the activity completion with an opaque size error. The reducer prunes
/// what runs leave behind, so what normally fills reduced state is active context.
/// Context is only as small as compaction keeps it, so this can still be reached.
pub const DEFAULT_BOOTSTRAP_PAYLOAD_BUDGET_BYTES: u64 = 1_500_000;

pub const FAKE_TOOL_NAME: &str = "agent_echo";

pub fn default_run_config() -> RunConfig {
    RunConfig::default()
}

pub fn default_instructions() -> &'static str {
    "You are Lightspeed, a concise personal assistant. Use available tools when useful, then answer plainly."
}

/// Storage activities that must outlast a store outage: there is no retry limit, so
/// a permanent failure has to reach the workflow as a non-retryable one, or it blocks
/// the session loop for good.
pub fn activity_options() -> ActivityOptions {
    ActivityOptions::with_start_to_close_timeout(DEFAULT_ACTIVITY_START_TO_CLOSE_TIMEOUT)
        .cancellation_token(temporalio_sdk::WorkflowCancellationToken::new())
        .build()
}

/// A sub-agent activity's budget across all its attempts, long enough to ride out
/// a store or Temporal outage. Past it the execution fails, which frees the parent
/// waiting on it through the recovery poll.
pub const SUBAGENT_ACTIVITY_SCHEDULE_TO_CLOSE: Duration = Duration::from_secs(15 * 60);

/// How often an execution waiting on a child asks whether the child's session
/// workflow has stopped. A stopped child sends no run terminal, and with no grant
/// deadline nothing else would end the wait.
pub const SUBAGENT_LIVENESS_CHECK_INTERVAL: Duration = Duration::from_secs(15 * 60);

/// Bounded options for a sub-agent execution's prepare, resolve and close. Retries
/// run until the schedule-to-close, so an outage of a few minutes costs nothing;
/// the activities mark what no retry can heal as non-retryable.
pub fn subagent_activity_options() -> ActivityOptions {
    ActivityOptions::with_close_timeouts(ActivityCloseTimeouts::ScheduleAndStartToClose {
        start_to_close: DEFAULT_ACTIVITY_START_TO_CLOSE_TIMEOUT,
        schedule_to_close: SUBAGENT_ACTIVITY_SCHEDULE_TO_CLOSE,
    })
    .cancellation_token(temporalio_sdk::WorkflowCancellationToken::new())
    .retry_policy(RetryPolicy {
        initial_interval: Some(
            Duration::from_secs(1)
                .try_into()
                .expect("static duration fits the proto range"),
        ),
        backoff_coefficient: 2.0,
        maximum_interval: Some(
            Duration::from_secs(60)
                .try_into()
                .expect("static duration fits the proto range"),
        ),
        maximum_attempts: 0,
        non_retryable_error_types: Vec::new(),
    })
    .build()
}

// Tool execution classes. Every tool activity carries a bounded
// operation deadline, a Temporal start-to-close, a schedule-to-close total
// deadline, and a bounded retry policy:
//
//   operation soft deadline < start-to-close <= schedule-to-close
//
// The operation deadline is enforced by the worker and returns an ordinary
// terminal tool failure; Temporal timeouts and exhausted retries are converted
// at the workflow boundary into terminal call results.

/// Worker-enforced operation deadline for interactive (filesystem, control,
/// concurrency) calls. Applies to local and remote transports alike.
pub const TOOL_INTERACTIVE_OPERATION_TIMEOUT: Duration = Duration::from_secs(90);
pub const TOOL_INTERACTIVE_START_TO_CLOSE: Duration = Duration::from_secs(120);
pub const TOOL_INTERACTIVE_SCHEDULE_TO_CLOSE: Duration = Duration::from_secs(600);

/// Worker-enforced operation deadline for bounded network-shaped calls (web,
/// agents).
pub const TOOL_REMOTE_OPERATION_TIMEOUT: Duration = Duration::from_secs(120);
pub const TOOL_REMOTE_START_TO_CLOSE: Duration = Duration::from_secs(150);
pub const TOOL_REMOTE_SCHEDULE_TO_CLOSE: Duration = Duration::from_secs(600);

/// Worker-enforced deadline for one attempt to ask another model. Images of the best
/// quality take minutes.
pub const TOOL_MODEL_CALL_OPERATION_TIMEOUT: Duration = Duration::from_secs(5 * 60);
pub const TOOL_MODEL_CALL_START_TO_CLOSE: Duration = Duration::from_secs(5 * 60 + 30);
/// Longest wait before another attempt, also if the provider asks for more.
pub const TOOL_MODEL_CALL_RETRY_MAX_INTERVAL: Duration = Duration::from_secs(60);
/// All attempts with the longest waits between them, and time for a queue.
pub const TOOL_MODEL_CALL_SCHEDULE_TO_CLOSE: Duration = Duration::from_secs(20 * 60);

/// Deployment-owned ceiling on a validated `run_process` timeout. The worker
/// clamps requested process timeouts to the same ceiling
/// (`tools::ToolLimits::max_process_timeout_ms`, asserted equal by a
/// temporal-runtime test); the process activity deadline derives from it.
pub const PROCESS_TIMEOUT_CEILING: Duration = Duration::from_secs(30 * 60);
/// Transport/completion grace added on top of the process timeout ceiling.
pub const TOOL_PROCESS_GRACE: Duration = Duration::from_secs(60);

/// Bounded attempts for calls whose admitted binding marks re-dispatch safe
/// (read-only operations). Everything else uses one attempt until downstream
/// idempotency exists. No tool activity has an unlimited retry policy.
pub const TOOL_RETRY_SAFE_MAX_ATTEMPTS: i32 = 3;

/// Bounded wait for a session's active environment to become reachable
/// before an environment-dependent call is re-dispatched. The wait is
/// a separate heartbeated activity so tool classes keep their own deadlines.
pub const ENVIRONMENT_READY_WAIT: Duration = Duration::from_secs(10 * 60);
/// Heartbeat interval budget for the readiness wait; the worker heartbeats
/// on every poll, well inside this window.
pub const ENVIRONMENT_READY_HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(60);
/// Worker poll cadence while waiting for readiness.
pub const ENVIRONMENT_READY_POLL_INTERVAL: Duration = Duration::from_secs(2);
/// Transport/completion grace added on top of the readiness wait.
pub const ENVIRONMENT_READY_GRACE: Duration = Duration::from_secs(30);

/// Deployment-owned ceiling on concurrently executing per-call tool
/// activities within one batch. Parallel-safe groups wider than this run as a
/// topped-up window, so one model turn cannot fan out unbounded host
/// connections or scans.
pub const MAX_CONCURRENT_TOOL_CALLS_PER_BATCH: usize = 8;

/// Bounded options for materializing a boundary-failure error blob. The
/// failure-conversion path must never reintroduce Temporal's default
/// unlimited retries; when these attempts are exhausted the workflow falls
/// back to the harness's well-known boundary-failure blob.
pub fn boundary_error_blob_activity_options() -> ActivityOptions {
    ActivityOptions::with_close_timeouts(ActivityCloseTimeouts::ScheduleAndStartToClose {
        start_to_close: Duration::from_secs(30),
        schedule_to_close: Duration::from_secs(120),
    })
    .cancellation_token(temporalio_sdk::WorkflowCancellationToken::new())
    .retry_policy(tool_retry_policy(TOOL_RETRY_SAFE_MAX_ATTEMPTS))
    .build()
}

/// How long the session waits for one code tool scope's bindings. The caller's own
/// preparation stops waiting after 45 s and a reply after that has no reader, so the
/// one attempt it gets has to finish inside that window.
pub const CODE_TOOL_PREPARE_SCOPE_START_TO_CLOSE: Duration = Duration::from_secs(38);
pub const CODE_TOOL_PREPARE_SCOPE_SCHEDULE_TO_CLOSE: Duration = Duration::from_secs(40);

/// Bounded options for preparing a code tool scope on the session's outer loop. A
/// failure rejects the scope, and the script reports it as a readable error.
pub fn code_tool_prepare_scope_activity_options() -> ActivityOptions {
    ActivityOptions::with_close_timeouts(ActivityCloseTimeouts::ScheduleAndStartToClose {
        start_to_close: CODE_TOOL_PREPARE_SCOPE_START_TO_CLOSE,
        schedule_to_close: CODE_TOOL_PREPARE_SCOPE_SCHEDULE_TO_CLOSE,
    })
    .cancellation_token(temporalio_sdk::WorkflowCancellationToken::new())
    .retry_policy(tool_retry_policy(1))
    .build()
}

/// Bounded options for one recovery poll of a started execution. It runs on the
/// session's outer loop, and when these attempts are exhausted the poll simply asks
/// again later, so it must never reintroduce Temporal's default unlimited retries.
pub fn recovery_poll_activity_options() -> ActivityOptions {
    ActivityOptions::with_close_timeouts(ActivityCloseTimeouts::ScheduleAndStartToClose {
        start_to_close: Duration::from_secs(60),
        schedule_to_close: Duration::from_secs(180),
    })
    .cancellation_token(temporalio_sdk::WorkflowCancellationToken::new())
    .retry_policy(tool_retry_policy(TOOL_RETRY_SAFE_MAX_ATTEMPTS))
    .build()
}

// External session environment calls. Each one is bounded: past its
// schedule-to-close the controller treats the agent instance as abandoned,
// records that it lost it, and keeps the instance id so a later start or
// cleanup can still stop it. Nothing waits on an unreachable environment.

/// One attempt of an environment call: an agent start, send or stop.
pub const EXTERNAL_ENVIRONMENT_CALL_START_TO_CLOSE: Duration = Duration::from_secs(60);
/// Every attempt of one environment call, long enough to ride out a
/// reconnecting daemon.
pub const EXTERNAL_ENVIRONMENT_CALL_SCHEDULE_TO_CLOSE: Duration = Duration::from_secs(120);
/// The journal pump heartbeats while it waits, so a cancelled pump returns
/// promptly and a lost worker is noticed within this.
pub const EXTERNAL_PUMP_HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(20);
/// Room past a pump's wait budget for the commit of its last page.
pub const EXTERNAL_PUMP_COMMIT_MARGIN: Duration = Duration::from_secs(60);

fn external_environment_retry_policy() -> RetryPolicy {
    RetryPolicy {
        initial_interval: Some(
            Duration::from_secs(1)
                .try_into()
                .expect("static duration fits the proto range"),
        ),
        backoff_coefficient: 2.0,
        maximum_interval: Some(
            Duration::from_secs(15)
                .try_into()
                .expect("static duration fits the proto range"),
        ),
        maximum_attempts: 0,
        non_retryable_error_types: Vec::new(),
    }
}

/// Options for an external session's agent start, send and stop.
pub fn external_environment_activity_options() -> ActivityOptions {
    ActivityOptions::with_close_timeouts(ActivityCloseTimeouts::ScheduleAndStartToClose {
        start_to_close: EXTERNAL_ENVIRONMENT_CALL_START_TO_CLOSE,
        schedule_to_close: EXTERNAL_ENVIRONMENT_CALL_SCHEDULE_TO_CLOSE,
    })
    .cancellation_token(temporalio_sdk::WorkflowCancellationToken::new())
    .retry_policy(external_environment_retry_policy())
    .build()
}

/// Options for one journal pump that waits up to `wait`. A cancelled pump is
/// awaited until it returns, so the controller never appends while one commits.
pub fn external_pump_activity_options(wait: Duration) -> ActivityOptions {
    let start_to_close = wait + EXTERNAL_PUMP_COMMIT_MARGIN;
    ActivityOptions::with_close_timeouts(ActivityCloseTimeouts::ScheduleAndStartToClose {
        start_to_close,
        schedule_to_close: start_to_close + EXTERNAL_ENVIRONMENT_CALL_SCHEDULE_TO_CLOSE,
    })
    .heartbeat_timeout(EXTERNAL_PUMP_HEARTBEAT_TIMEOUT)
    .cancellation_type(ActivityCancellationType::WaitCancellationCompleted)
    .cancellation_token(temporalio_sdk::WorkflowCancellationToken::new())
    .retry_policy(external_environment_retry_policy())
    .build()
}

// LLM provider activity policy. Generation and compaction execute one
// bounded provider call per attempt; Temporal owns durable backoff between
// attempts. Only the typed `llm_provider_transient` application failure is
// retryable — terminal provider errors complete the activity with a failed
// generation result and never retry.

/// Start-to-close covers one provider attempt: the transport request
/// ceiling (600s, `HttpClientConfig::default`) plus completion grace.
pub const LLM_START_TO_CLOSE: Duration = Duration::from_secs(630);
/// The authoritative total retry budget across all attempts and backoff:
/// room for two full-length attempts.
pub const LLM_SCHEDULE_TO_CLOSE: Duration = Duration::from_secs(21 * 60);
pub const LLM_RETRY_INITIAL_INTERVAL: Duration = Duration::from_secs(2);
pub const LLM_RETRY_MAX_INTERVAL: Duration = Duration::from_secs(60);
pub const LLM_RETRY_BACKOFF_COEFFICIENT: f64 = 2.0;
pub const LLM_RETRY_MAX_ATTEMPTS: i32 = 15;

// Active-run control. Provider and tool activities heartbeat so a
// workflow-side `TryCancel` reaches the worker; the worker then abandons the
// in-flight provider request or tool execution. Temporal throttles
// heartbeats to 0.8 × the timeout, which bounds cancellation latency.

/// Heartbeat timeout for cancellable provider/tool activities. Cancellation
/// reaches the worker within ~0.8 × this value.
pub const ACTIVITY_CANCELLATION_HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(10);
/// Worker-side heartbeat ticker for cancellable activities (the SDK throttles
/// to 0.8 × the heartbeat timeout regardless).
pub const ACTIVITY_CANCELLATION_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(2);

/// Temporal options for the `llm_generate` and `context_compact` provider
/// activities. Bounded in attempts and wall-clock time; never Temporal's
/// default unlimited retries. Heartbeated so the session workflow can cancel
/// an in-flight generation.
pub fn llm_activity_options() -> ActivityOptions {
    ActivityOptions::with_close_timeouts(ActivityCloseTimeouts::ScheduleAndStartToClose {
        start_to_close: LLM_START_TO_CLOSE,
        schedule_to_close: LLM_SCHEDULE_TO_CLOSE,
    })
    .heartbeat_timeout(ACTIVITY_CANCELLATION_HEARTBEAT_TIMEOUT)
    .cancellation_token(temporalio_sdk::WorkflowCancellationToken::new())
    .retry_policy(RetryPolicy {
        initial_interval: Some(
            LLM_RETRY_INITIAL_INTERVAL
                .try_into()
                .expect("static duration fits the proto range"),
        ),
        backoff_coefficient: LLM_RETRY_BACKOFF_COEFFICIENT,
        maximum_interval: Some(
            LLM_RETRY_MAX_INTERVAL
                .try_into()
                .expect("static duration fits the proto range"),
        ),
        maximum_attempts: LLM_RETRY_MAX_ATTEMPTS,
        non_retryable_error_types: Vec::new(),
    })
    .build()
}

fn tool_retry_policy(max_attempts: i32) -> RetryPolicy {
    RetryPolicy {
        initial_interval: Some(
            Duration::from_secs(1)
                .try_into()
                .expect("static duration fits the proto range"),
        ),
        backoff_coefficient: 2.0,
        maximum_interval: Some(
            Duration::from_secs(10)
                .try_into()
                .expect("static duration fits the proto range"),
        ),
        maximum_attempts: max_attempts,
        non_retryable_error_types: Vec::new(),
    }
}

/// Worker-enforced operation deadline for one tool call of the given class.
pub fn tool_call_operation_timeout(class: ToolExecutionClass) -> Duration {
    match class {
        ToolExecutionClass::Interactive => TOOL_INTERACTIVE_OPERATION_TIMEOUT,
        ToolExecutionClass::RemoteInteractive => TOOL_REMOTE_OPERATION_TIMEOUT,
        ToolExecutionClass::ModelCall => TOOL_MODEL_CALL_OPERATION_TIMEOUT,
        ToolExecutionClass::Process => PROCESS_TIMEOUT_CEILING + TOOL_PROCESS_GRACE,
        ToolExecutionClass::Bulk => Duration::from_secs(24 * 60 * 60),
    }
}

/// Temporal options for one per-call tool activity, selected from the
/// admitted execution binding rather than model-controlled input.
pub fn tool_call_activity_options(execution: ToolExecutionSpec) -> ActivityOptions {
    let (start_to_close, schedule_to_close) = match execution.class {
        ToolExecutionClass::Interactive => (
            TOOL_INTERACTIVE_START_TO_CLOSE,
            TOOL_INTERACTIVE_SCHEDULE_TO_CLOSE,
        ),
        ToolExecutionClass::RemoteInteractive => {
            (TOOL_REMOTE_START_TO_CLOSE, TOOL_REMOTE_SCHEDULE_TO_CLOSE)
        }
        ToolExecutionClass::ModelCall => (
            TOOL_MODEL_CALL_START_TO_CLOSE,
            TOOL_MODEL_CALL_SCHEDULE_TO_CLOSE,
        ),
        ToolExecutionClass::Bulk => {
            let start_to_close = Duration::from_secs(24 * 60 * 60) + TOOL_PROCESS_GRACE;
            (start_to_close, start_to_close + TOOL_PROCESS_GRACE)
        }
        ToolExecutionClass::Process => {
            let start_to_close = PROCESS_TIMEOUT_CEILING + TOOL_PROCESS_GRACE * 2;
            (
                start_to_close,
                start_to_close * TOOL_RETRY_SAFE_MAX_ATTEMPTS as u32,
            )
        }
    };
    let max_attempts = if execution.retry_safe && execution.class != ToolExecutionClass::Bulk {
        TOOL_RETRY_SAFE_MAX_ATTEMPTS
    } else {
        1
    };
    ActivityOptions::with_close_timeouts(ActivityCloseTimeouts::ScheduleAndStartToClose {
        start_to_close,
        schedule_to_close,
    })
    .heartbeat_timeout(ACTIVITY_CANCELLATION_HEARTBEAT_TIMEOUT)
    .cancellation_token(temporalio_sdk::WorkflowCancellationToken::new())
    .retry_policy(tool_retry_policy(max_attempts))
    .build()
}

/// Temporal options for the `await_environment_ready` activity: one long,
/// heartbeated attempt window plus bounded retries for infrastructure
/// failures. Never Temporal's default unlimited retries.
pub fn environment_ready_activity_options() -> ActivityOptions {
    let start_to_close = ENVIRONMENT_READY_WAIT + ENVIRONMENT_READY_GRACE;
    ActivityOptions::with_close_timeouts(ActivityCloseTimeouts::ScheduleAndStartToClose {
        start_to_close,
        schedule_to_close: start_to_close * 2,
    })
    .heartbeat_timeout(ENVIRONMENT_READY_HEARTBEAT_TIMEOUT)
    .cancellation_token(temporalio_sdk::WorkflowCancellationToken::new())
    .retry_policy(tool_retry_policy(TOOL_RETRY_SAFE_MAX_ATTEMPTS))
    .build()
}

/// How long a command, or the end of a run, waits for a sync of connected workspaces.
pub const WORKSPACE_SYNC_WAIT: Duration = Duration::from_secs(10);

/// Once: the end of the run waits for it, and the syncs go on without it.
pub fn sync_workspaces_activity_options() -> ActivityOptions {
    ActivityOptions::with_close_timeouts(ActivityCloseTimeouts::ScheduleAndStartToClose {
        start_to_close: WORKSPACE_SYNC_WAIT + Duration::from_secs(10),
        schedule_to_close: WORKSPACE_SYNC_WAIT + Duration::from_secs(30),
    })
    .cancellation_token(temporalio_sdk::WorkflowCancellationToken::new())
    .retry_policy(tool_retry_policy(1))
    .build()
}

/// How long one request waits for the commands on a machine to end. It is made again
/// for as long as they run, so this only decides how often a long wait shows up in the
/// history of the session.
pub const COMMAND_WATCH_WINDOW: Duration = Duration::from_secs(15 * 60);

/// The queue for requests that only wait for commands. They hold their slot for as
/// long as a command runs, so they must never compete with model and tool calls.
pub fn command_watch_task_queue(sessions_queue: &str) -> String {
    format!("{sessions_queue}-watch")
}

/// Asking again never does harm, so only the end of the commands ends this.
pub fn watch_commands_activity_options(sessions_queue: &str) -> ActivityOptions {
    ActivityOptions::with_start_to_close_timeout(COMMAND_WATCH_WINDOW + TOOL_PROCESS_GRACE)
        .task_queue(command_watch_task_queue(sessions_queue))
        .heartbeat_timeout(ACTIVITY_CANCELLATION_HEARTBEAT_TIMEOUT)
        .cancellation_token(temporalio_sdk::WorkflowCancellationToken::new())
        .retry_policy(patient_retry_policy())
        .build()
}

/// How long a closed session still tries to reach a machine to stop a command on it.
pub const CLOSED_SESSION_STOPS_FOR: Duration = Duration::from_secs(10 * 60);

/// Longest pause between attempts to stop a command. Its machine may be away for days.
const STOP_COMMAND_MAX_INTERVAL: Duration = Duration::from_secs(5 * 60);

/// The session has said that the command was stopped, so it tries for as long as it is
/// open. A closed one has to end at some point.
pub fn stop_command_activity_options(sessions_queue: &str, open: bool) -> ActivityOptions {
    let options = if open {
        ActivityOptions::with_start_to_close_timeout(TOOL_REMOTE_START_TO_CLOSE)
    } else {
        ActivityOptions::with_close_timeouts(ActivityCloseTimeouts::ScheduleAndStartToClose {
            start_to_close: TOOL_REMOTE_START_TO_CLOSE,
            schedule_to_close: CLOSED_SESSION_STOPS_FOR,
        })
    };
    options
        .task_queue(command_watch_task_queue(sessions_queue))
        .cancellation_token(temporalio_sdk::WorkflowCancellationToken::new())
        .retry_policy(RetryPolicy {
            maximum_interval: Some(
                STOP_COMMAND_MAX_INTERVAL
                    .try_into()
                    .expect("static duration fits the proto range"),
            ),
            ..patient_retry_policy()
        })
        .build()
}

fn patient_retry_policy() -> RetryPolicy {
    RetryPolicy {
        maximum_interval: Some(
            Duration::from_secs(60)
                .try_into()
                .expect("static duration fits the proto range"),
        ),
        maximum_attempts: 0,
        ..tool_retry_policy(1)
    }
}

/// Temporal options for the batch tool activity, which runs a batch's `await` and
/// workflow-tool calls once its other calls have finished. Bounded: one attempt and
/// an explicit total deadline, never Temporal's default unlimited retries.
pub fn tool_batch_activity_options() -> ActivityOptions {
    ActivityOptions::with_close_timeouts(ActivityCloseTimeouts::ScheduleAndStartToClose {
        start_to_close: DEFAULT_ACTIVITY_START_TO_CLOSE_TIMEOUT,
        schedule_to_close: DEFAULT_ACTIVITY_START_TO_CLOSE_TIMEOUT + Duration::from_secs(60),
    })
    .heartbeat_timeout(ACTIVITY_CANCELLATION_HEARTBEAT_TIMEOUT)
    .cancellation_token(temporalio_sdk::WorkflowCancellationToken::new())
    .retry_policy(tool_retry_policy(1))
    .build()
}

#[cfg(test)]
mod tests {
    use super::*;

    use temporalio_sdk::ActivityCloseTimeouts;

    #[test]
    fn activity_options_use_extended_start_to_close_timeout() {
        assert_eq!(
            activity_options().close_timeouts,
            ActivityCloseTimeouts::StartToClose(DEFAULT_ACTIVITY_START_TO_CLOSE_TIMEOUT)
        );
    }

    #[test]
    fn subagent_activities_have_a_bounded_budget_and_the_shared_options_stay_unbounded() {
        let options = subagent_activity_options();
        assert_eq!(
            options.close_timeouts,
            ActivityCloseTimeouts::ScheduleAndStartToClose {
                start_to_close: DEFAULT_ACTIVITY_START_TO_CLOSE_TIMEOUT,
                schedule_to_close: SUBAGENT_ACTIVITY_SCHEDULE_TO_CLOSE,
            }
        );
        assert!(SUBAGENT_ACTIVITY_SCHEDULE_TO_CLOSE >= Duration::from_secs(10 * 60));
        assert!(SUBAGENT_ACTIVITY_SCHEDULE_TO_CLOSE <= Duration::from_secs(15 * 60));
        assert!(SUBAGENT_ACTIVITY_SCHEDULE_TO_CLOSE > DEFAULT_ACTIVITY_START_TO_CLOSE_TIMEOUT);
        assert!(options.retry_policy.is_some());

        let shared = activity_options();
        assert!(shared.retry_policy.is_none());
    }

    fn all_execution_specs() -> impl Iterator<Item = ToolExecutionSpec> {
        [
            ToolExecutionClass::Interactive,
            ToolExecutionClass::RemoteInteractive,
            ToolExecutionClass::ModelCall,
            ToolExecutionClass::Process,
            ToolExecutionClass::Bulk,
        ]
        .into_iter()
        .flat_map(|class| {
            [false, true]
                .into_iter()
                .map(move |retry_safe| ToolExecutionSpec::new(class, retry_safe))
        })
    }

    #[test]
    fn tool_call_options_keep_the_deadline_invariant_for_every_class() {
        for execution in all_execution_specs() {
            let options = tool_call_activity_options(execution);
            let ActivityCloseTimeouts::ScheduleAndStartToClose {
                start_to_close,
                schedule_to_close,
            } = options.close_timeouts
            else {
                panic!("tool call options must bound both timeouts");
            };
            let operation = tool_call_operation_timeout(execution.class);
            assert!(
                operation < start_to_close,
                "{execution:?}: operation deadline must undercut start-to-close"
            );
            assert!(
                start_to_close <= schedule_to_close,
                "{execution:?}: start-to-close must not exceed schedule-to-close"
            );
        }
    }

    #[test]
    fn environment_ready_options_are_heartbeated_bounded_and_leave_tool_classes_alone() {
        let options = environment_ready_activity_options();
        let ActivityCloseTimeouts::ScheduleAndStartToClose {
            start_to_close,
            schedule_to_close,
        } = options.close_timeouts
        else {
            panic!("readiness options must bound both timeouts");
        };
        assert!(start_to_close > ENVIRONMENT_READY_WAIT);
        assert!(schedule_to_close >= start_to_close);
        assert_eq!(
            options.heartbeat_timeout,
            Some(ENVIRONMENT_READY_HEARTBEAT_TIMEOUT)
        );
        assert!(ENVIRONMENT_READY_POLL_INTERVAL < ENVIRONMENT_READY_HEARTBEAT_TIMEOUT);
        let retry = options.retry_policy.expect("bounded retry policy");
        assert!(retry.raw().maximum_attempts > 0);
        // The readiness wait must not have loosened the per-class tool
        // deadlines: interactive calls stay well below the wait window.
        assert!(TOOL_INTERACTIVE_START_TO_CLOSE < ENVIRONMENT_READY_WAIT);
        assert!(TOOL_REMOTE_START_TO_CLOSE < ENVIRONMENT_READY_WAIT);
    }

    #[test]
    fn no_tool_activity_has_an_unlimited_retry_policy() {
        for execution in all_execution_specs() {
            let retry = tool_call_activity_options(execution)
                .retry_policy
                .expect("tool call options declare a retry policy");
            let expected = if execution.retry_safe && execution.class != ToolExecutionClass::Bulk {
                TOOL_RETRY_SAFE_MAX_ATTEMPTS
            } else {
                1
            };
            assert_eq!(retry.raw().maximum_attempts, expected, "{execution:?}");
        }
        let batch_retry = tool_batch_activity_options()
            .retry_policy
            .expect("batch options declare a retry policy");
        assert_eq!(batch_retry.raw().maximum_attempts, 1);
        let blob_retry = boundary_error_blob_activity_options()
            .retry_policy
            .expect("boundary blob options declare a retry policy");
        assert_eq!(
            blob_retry.raw().maximum_attempts,
            TOOL_RETRY_SAFE_MAX_ATTEMPTS
        );
        assert!(matches!(
            boundary_error_blob_activity_options().close_timeouts,
            ActivityCloseTimeouts::ScheduleAndStartToClose { .. }
        ));
    }

    #[test]
    fn waiting_for_commands_has_a_queue_of_its_own_and_never_gives_up() {
        let watch = watch_commands_activity_options("sessions");
        assert_eq!(watch.task_queue.as_deref(), Some("sessions-watch"));
        assert_eq!(watch.retry_policy.unwrap().raw().maximum_attempts, 0);
        assert!(matches!(
            watch.close_timeouts,
            ActivityCloseTimeouts::StartToClose(limit) if limit > COMMAND_WATCH_WINDOW
        ));
        // An open session keeps trying to stop a command, and a closed one has to end.
        let stop = stop_command_activity_options("sessions", true);
        assert_eq!(stop.task_queue.as_deref(), Some("sessions-watch"));
        assert_eq!(stop.retry_policy.unwrap().raw().maximum_attempts, 0);
        assert!(matches!(
            stop.close_timeouts,
            ActivityCloseTimeouts::StartToClose(_)
        ));
        assert!(matches!(
            stop_command_activity_options("sessions", false).close_timeouts,
            ActivityCloseTimeouts::ScheduleAndStartToClose {
                schedule_to_close: CLOSED_SESSION_STOPS_FOR,
                ..
            }
        ));
    }

    #[test]
    fn preparing_a_code_tool_scope_gets_one_attempt_inside_its_callers_wait() {
        let options = code_tool_prepare_scope_activity_options();
        assert_eq!(
            options
                .retry_policy
                .expect("declares a retry policy")
                .raw()
                .maximum_attempts,
            1
        );
        assert!(matches!(
            options.close_timeouts,
            ActivityCloseTimeouts::ScheduleAndStartToClose {
                start_to_close: CODE_TOOL_PREPARE_SCOPE_START_TO_CLOSE,
                schedule_to_close: CODE_TOOL_PREPARE_SCOPE_SCHEDULE_TO_CLOSE,
            }
        ));
        assert!(
            CODE_TOOL_PREPARE_SCOPE_START_TO_CLOSE <= CODE_TOOL_PREPARE_SCOPE_SCHEDULE_TO_CLOSE
        );
    }

    #[test]
    fn llm_options_keep_the_deadline_invariant_and_a_bounded_retry_policy() {
        let options = llm_activity_options();
        let ActivityCloseTimeouts::ScheduleAndStartToClose {
            start_to_close,
            schedule_to_close,
        } = options.close_timeouts
        else {
            panic!("llm options must bound both timeouts");
        };
        assert_eq!(start_to_close, LLM_START_TO_CLOSE);
        assert_eq!(schedule_to_close, LLM_SCHEDULE_TO_CLOSE);
        assert!(start_to_close <= schedule_to_close);
        // Schedule-to-close is the authoritative total budget; it must leave
        // room for more than one attempt or retries are silently disabled.
        assert!(schedule_to_close >= start_to_close * 2);

        let retry = options
            .retry_policy
            .expect("llm options declare a retry policy");
        assert_eq!(retry.raw().maximum_attempts, LLM_RETRY_MAX_ATTEMPTS);
        assert!(retry.raw().maximum_attempts > 1);
        assert_eq!(
            retry.raw().maximum_interval,
            Some(
                LLM_RETRY_MAX_INTERVAL
                    .try_into()
                    .expect("static duration fits the proto range")
            )
        );
    }

    #[test]
    fn retry_safe_calls_get_headroom_for_their_attempts() {
        let execution = ToolExecutionSpec::new(ToolExecutionClass::Interactive, true);
        let ActivityCloseTimeouts::ScheduleAndStartToClose {
            start_to_close,
            schedule_to_close,
        } = tool_call_activity_options(execution).close_timeouts
        else {
            panic!("tool call options must bound both timeouts");
        };
        assert!(schedule_to_close >= start_to_close * TOOL_RETRY_SAFE_MAX_ATTEMPTS as u32);
        let attempts = TOOL_RETRY_SAFE_MAX_ATTEMPTS as u32;
        assert!(
            TOOL_MODEL_CALL_SCHEDULE_TO_CLOSE
                > TOOL_MODEL_CALL_START_TO_CLOSE * attempts
                    + TOOL_MODEL_CALL_RETRY_MAX_INTERVAL * (attempts - 1)
        );
    }
}
