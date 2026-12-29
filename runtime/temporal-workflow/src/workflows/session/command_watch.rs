//! The session watches its own running commands. For each machine it keeps one long
//! request, which returns as soon as one of the commands on it has ended, and it stops
//! commands that nobody owns any more. Both run beside the session loop, so a machine
//! that does not answer never holds up the session.
//!
//! What to watch follows from durable promises alone. A request that is lost with a
//! worker or left behind by a continue-as-new is simply made again.

use std::{future::Future, pin::Pin, task::Poll};

use temporalio_sdk::{ActivityExecutionError, CancellableFuture};

use super::*;
use crate::{
    CommandStop, WatchCommandsActivityRequest, WatchCommandsActivityResult, WatchedCommand,
    workflows::WorkflowContextExt as _,
};

/// How long a machine is left alone after a request about it failed for good. Its own
/// retries have been used up by then.
const RETRY_AFTER_FAILURE: Duration = Duration::from_secs(30);

type ByEnvironment = BTreeMap<String, BTreeSet<WatchedCommand>>;

/// The running commands somebody waits for: those of the active run, detached ones
/// with a follow-up, and whatever an await names. A quiet command is on its own.
fn wanted(state: &AgentSessionWorkflow) -> ByEnvironment {
    let core = &state.core_state;
    let mut wanted = ByEnvironment::new();
    if !state.ready || !is_open(state) {
        return wanted;
    }
    let awaited = awaited_promises(core);
    for promise in core.promises.pending() {
        let harness::PromiseSource::Process {
            environment_id,
            process_id,
            ..
        } = &promise.source
        else {
            continue;
        };
        if (promise.is_quiet() && !awaited.contains(&promise.promise_id))
            || state.settled_commands.contains(&promise.promise_id)
        {
            continue;
        }
        wanted
            .entry(environment_id.as_str().to_owned())
            .or_default()
            .insert(WatchedCommand {
                promise_id: promise.promise_id.clone(),
                process_id: process_id.clone(),
            });
    }
    wanted
}

fn is_open(state: &AgentSessionWorkflow) -> bool {
    state.core_state.lifecycle.status == CoreAgentStatus::Open
}

fn awaited_promises(core: &CoreAgentState) -> BTreeSet<harness::PromiseId> {
    let parked = awaits::parked_tool_batch(core).map(|parked| parked.suspension);
    let scripts = core
        .code_tools
        .scopes
        .values()
        .flat_map(|scope| scope.calls.values())
        .filter_map(|call| match &call.status {
            harness::CodeToolCallStatus::Waiting { suspension } => Some(suspension.clone()),
            _ => None,
        });
    parked
        .into_iter()
        .chain(scripts)
        .flat_map(|suspension| suspension.spec().promise_ids.clone())
        .collect()
}

/// How many of the latest cancelled commands are stopped again after a restart. A stop
/// goes out right after its cancellation, so only the last few can have been lost.
const REPEATED_STOPS: usize = 16;

/// A command the session gave up. It leaves the state once its machine was told.
pub(super) fn queue_stop(state: &mut AgentSessionWorkflow, source: &harness::PromiseSource) {
    queue(state, source, CommandStop::Cancelled);
}

fn queue(state: &mut AgentSessionWorkflow, source: &harness::PromiseSource, reason: CommandStop) {
    if let harness::PromiseSource::Process {
        environment_id,
        process_id,
        ..
    } = source
    {
        state.pending_command_stops.insert(
            process_id.clone(),
            crate::PendingCommandStop {
                environment_id: environment_id.as_str().to_owned(),
                reason,
            },
        );
    }
}

/// The call that starts this command ended without a result that anybody took. So the
/// command has no promise, and nothing but its name is left of it.
pub(super) fn give_up_start(
    ctx: &WorkflowContext<AgentSessionWorkflow>,
    command: Option<harness::StartedCommand>,
) {
    if let Some(command) = command {
        ctx.state_mut(|state| queue_start(state, command));
    }
}

fn queue_start(state: &mut AgentSessionWorkflow, command: harness::StartedCommand) {
    state.pending_command_stops.insert(
        command.process_id,
        crate::PendingCommandStop {
            environment_id: command.environment_id.as_str().to_owned(),
            reason: CommandStop::CallGivenUp,
        },
    );
}

/// Calls that were under way when the execution stopped. Their run fails, so their
/// results will not come.
pub(super) fn give_up_unfinished_starts(state: &mut AgentSessionWorkflow) {
    let Some(session_id) = state.session_id.clone() else {
        return;
    };
    let core = &state.core_state;
    let batch = harness::next_tool_batch_request(&session_id, core)
        .ok()
        .flatten();
    let scripts = core
        .code_tools
        .scopes
        .iter()
        .flat_map(|(execution, scope)| {
            scope.calls.keys().filter_map(|request_id| {
                harness::code_tool_request(&session_id, core, execution, request_id).ok()
            })
        });
    let started = batch
        .into_iter()
        .chain(scripts)
        .flat_map(|request| {
            (0..request.calls.len()).filter_map(move |index| request.started_command(index))
        })
        .collect::<Vec<_>>();
    for command in started {
        queue_start(state, command);
    }
}

/// After a restart nothing says whether a stop went out, so the recent ones go out
/// again. Stopping a command twice, or one that ended, does nothing. Most were stopped
/// long ago, which is no reason to wake a machine.
pub(super) fn queue_recent_stops(state: &mut AgentSessionWorkflow) {
    let sources = state
        .core_state
        .promises
        .promises
        .values()
        .rev()
        .filter(|promise| {
            promise.status == harness::PromiseStatus::Cancelled
                && matches!(promise.source, harness::PromiseSource::Process { .. })
        })
        .take(REPEATED_STOPS)
        .map(|promise| promise.source.clone())
        .collect::<Vec<_>>();
    for source in &sources {
        queue(state, source, CommandStop::Repeated);
    }
}

enum Task<'a> {
    Watch {
        environment_id: String,
        commands: BTreeSet<WatchedCommand>,
        request: BoxedActivity<'a, Result<WatchCommandsActivityResult, ActivityExecutionError>>,
    },
    Stop {
        process_id: String,
        /// Whether the session was open when this was sent.
        open: bool,
        request: BoxedActivity<'a, Result<(), ActivityExecutionError>>,
    },
    /// A machine whose request failed, until it is asked again.
    Pause {
        environment_id: String,
        over: Pin<Box<dyn Future<Output = ()> + 'a>>,
    },
}

type BoxedActivity<'a, T> = Pin<Box<dyn CancellableFuture<Output = T> + 'a>>;

enum Finished {
    Watch(Result<WatchCommandsActivityResult, ActivityExecutionError>),
    Stop(Result<(), ActivityExecutionError>),
    Pause,
}

impl Task<'_> {
    fn poll(&mut self, cx: &mut std::task::Context<'_>) -> Poll<Finished> {
        match self {
            Self::Watch { request, .. } => request.as_mut().poll(cx).map(Finished::Watch),
            Self::Stop { request, .. } => request.as_mut().poll(cx).map(Finished::Stop),
            Self::Pause { over, .. } => over.as_mut().poll(cx).map(|()| Finished::Pause),
        }
    }

    fn watches(&self, environment: &str) -> bool {
        matches!(self, Self::Watch { environment_id, .. } | Self::Pause { environment_id, .. } if environment_id == environment)
    }
}

/// Runs beside the session loop for as long as the workflow does. Futures of the SDK
/// are polled directly, as in the code tool dispatcher.
pub(super) async fn run_watch_loop(ctx: WorkflowContext<AgentSessionWorkflow>) {
    let activities = ctx.clone();
    let mut tasks: Vec<Task<'_>> = Vec::new();
    loop {
        let wanted_now = ctx.state(wanted);
        let open = ctx.state(is_open);
        let mut position = 0;
        while position < tasks.len() {
            let outdated = match &tasks[position] {
                Task::Watch {
                    environment_id,
                    commands,
                    ..
                } => wanted_now
                    .get(environment_id)
                    .is_none_or(|wanted| !wanted.is_subset(commands)),
                // A closed session stops trying at some point.
                Task::Stop { open: sent, .. } => *sent && !open,
                Task::Pause { .. } => false,
            };
            if !outdated {
                position += 1;
                continue;
            }
            match tasks.remove(position) {
                Task::Watch { mut request, .. } => {
                    request.as_ref().get_ref().cancel();
                    let _ = request.as_mut().await;
                }
                Task::Stop { mut request, .. } => {
                    request.as_ref().get_ref().cancel();
                    let _ = request.as_mut().await;
                }
                Task::Pause { .. } => {}
            }
        }
        for (environment_id, commands) in &wanted_now {
            if tasks.iter().any(|task| task.watches(environment_id)) {
                continue;
            }
            tasks.push(Task::Watch {
                environment_id: environment_id.clone(),
                commands: commands.clone(),
                request: Box::pin(activities.execute_activity(
                    WorkflowActivities::watch_commands,
                    WatchCommandsActivityRequest {
                        environment_id: environment_id.clone(),
                        commands: commands.iter().cloned().collect(),
                    },
                    crate::watch_commands_activity_options(activities.task_queue()),
                )),
            });
        }
        let stops = ctx.state(|state| state.pending_command_stops.clone());
        for (process_id, stop) in stops {
            let sent = tasks.iter().any(
                |task| matches!(task, Task::Stop { process_id: sent, .. } if *sent == process_id),
            );
            if sent {
                continue;
            }
            tasks.push(Task::Stop {
                process_id: process_id.clone(),
                open,
                request: Box::pin(activities.execute_activity(
                    WorkflowActivities::stop_command,
                    crate::StopCommandActivityRequest {
                        environment_id: stop.environment_id,
                        process_id,
                        reason: stop.reason,
                    },
                    crate::stop_command_activity_options(activities.task_queue(), open),
                )),
            });
        }

        let stopping = tasks
            .iter()
            .filter_map(|task| match task {
                Task::Stop { process_id, .. } => Some(process_id.clone()),
                Task::Watch { .. } | Task::Pause { .. } => None,
            })
            .collect::<BTreeSet<_>>();
        let finished = {
            let changed = ctx.wait_for_state(move |state| {
                wanted(state) != wanted_now
                    || (open && !is_open(state))
                    || state
                        .pending_command_stops
                        .keys()
                        .any(|process_id| !stopping.contains(process_id))
            });
            let next = futures::future::poll_fn(|cx| {
                for (index, task) in tasks.iter_mut().enumerate() {
                    if let Poll::Ready(finished) = task.poll(cx) {
                        return Poll::Ready((index, finished));
                    }
                }
                Poll::Pending
            })
            .fuse();
            pin_mut!(changed, next);
            select_biased! {
                finished = next => Some(finished),
                _ = changed => None,
            }
        };
        let Some((index, finished)) = finished else {
            continue;
        };
        ctx.state_mut(|state| state.history_grew = true);
        match (tasks.remove(index), finished) {
            (Task::Watch { .. }, Finished::Watch(Ok(result))) => settle(&ctx, result),
            (Task::Watch { environment_id, .. }, Finished::Watch(Err(error))) => {
                record_warning(
                    &ctx,
                    format!("watching the commands on {environment_id} failed: {error}"),
                );
                tasks.push(Task::Pause {
                    environment_id,
                    over: Box::pin(activities.timer(RETRY_AFTER_FAILURE).map(|_| ())),
                });
            }
            (Task::Stop { process_id, .. }, Finished::Stop(outcome)) => {
                if let Err(error) = outcome {
                    record_warning(
                        &ctx,
                        format!(
                            "a command may still be running, because stopping it failed: {error}"
                        ),
                    );
                }
                ctx.state_mut(|state| {
                    state.pending_command_stops.remove(&process_id);
                });
            }
            _ => {}
        }
    }
}

/// Hand the ends to the ordinary promise resolution, where the first writer wins. A
/// call of the model may have seen the same end at the same time.
fn settle(ctx: &WorkflowContext<AgentSessionWorkflow>, result: WatchCommandsActivityResult) {
    ctx.state_mut(|state| {
        let pending = state
            .core_state
            .promises
            .pending()
            .map(|promise| promise.promise_id.clone())
            .collect::<BTreeSet<_>>();
        state.settled_commands.retain(|id| pending.contains(id));
        for ended in result.ended {
            if !pending.contains(&ended.promise_id) {
                continue;
            }
            state.settled_commands.insert(ended.promise_id.clone());
            state.queue_admission(AgentAdmission {
                command: CoreAgentCommand::ResolvePromise {
                    promise_id: ended.promise_id,
                    resolution: ended.resolution,
                },
                correlation_token: None,
            });
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use harness::{
        Promise, PromiseId, PromiseOwnership, PromiseScope, PromiseSource, PromiseStatus,
    };

    fn command(number: u64, environment: &str) -> Promise {
        Promise {
            promise_id: PromiseId::from_number(number),
            source: PromiseSource::Process {
                environment_id: harness::EnvironmentId::new(environment),
                process_id: format!("cmd-{number}"),
                command: "npm test".to_owned(),
            },
            scope: PromiseScope::Run {
                run_id: harness::RunId::new(1),
            },
            ownership: PromiseOwnership::Model,
            status: PromiseStatus::Pending,
            payload_ref: None,
            error_ref: None,
            deadline_at_ms: None,
            notify: true,
            summary: None,
            delivered: false,
        }
    }

    fn session(promises: impl IntoIterator<Item = Promise>) -> AgentSessionWorkflow {
        let mut state = AgentSessionWorkflow {
            ready: true,
            ..Default::default()
        };
        state.core_state.lifecycle.status = CoreAgentStatus::Open;
        for promise in promises {
            state
                .core_state
                .promises
                .promises
                .insert(promise.promise_id.clone(), promise);
        }
        state
    }

    fn watched(state: &AgentSessionWorkflow) -> Vec<(String, Vec<u64>)> {
        wanted(state)
            .into_iter()
            .map(|(environment, commands)| {
                let numbers = commands
                    .iter()
                    .map(|command| command.promise_id.number())
                    .collect();
                (environment, numbers)
            })
            .collect()
    }

    #[test]
    fn one_request_covers_the_commands_of_a_machine_that_somebody_waits_for() {
        let mut quiet = command(3, "a");
        quiet.scope = PromiseScope::Session;
        quiet.notify = false;
        let mut followed = command(4, "a");
        followed.scope = PromiseScope::Session;
        let mut ended = command(5, "a");
        ended.status = PromiseStatus::Resolved;
        let mut timer = command(6, "a");
        timer.source = PromiseSource::Timer { fire_at_ms: 1 };
        let state = session([
            command(1, "a"),
            command(2, "b"),
            quiet,
            followed,
            ended,
            timer,
        ]);
        assert_eq!(
            watched(&state),
            [("a".to_owned(), vec![1, 4]), ("b".to_owned(), vec![2])]
        );
    }

    #[test]
    fn nothing_is_watched_before_the_session_is_ready_or_once_it_is_closed() {
        let mut state = session([command(1, "a")]);
        state.ready = false;
        assert!(watched(&state).is_empty());
        state.ready = true;
        state.core_state.lifecycle.status = CoreAgentStatus::Closed;
        assert!(watched(&state).is_empty());
    }

    #[test]
    fn an_end_that_waits_for_its_admission_is_not_watched_again() {
        let mut state = session([command(1, "a"), command(2, "a")]);
        state.settled_commands.insert(PromiseId::from_number(1));
        assert_eq!(watched(&state), [("a".to_owned(), vec![2])]);
    }

    #[test]
    fn a_quiet_command_is_watched_while_an_await_names_it() {
        let mut quiet = command(1, "a");
        quiet.scope = PromiseScope::Session;
        quiet.notify = false;
        let mut state = session([quiet]);
        assert!(watched(&state).is_empty());
        let batch_id = harness::ToolBatchId::new(1);
        let run_id = harness::RunId::new(1);
        let mut run = control::tests::state_with_run(RunStatus::Parked, Some(1))
            .runs
            .active
            .expect("a run");
        run.tool_batches.insert(
            batch_id,
            harness::ActiveToolBatch {
                batch_id,
                run_id,
                turn_id: harness::TurnId::new(1),
                calls: Vec::new(),
                promise_id_base: 1,
            },
        );
        run.parked_tool_batch = Some(harness::ParkedToolBatch {
            batch_id,
            suspension: harness::ToolBatchSuspension::AwaitTool {
                call_id: harness::ToolCallId::new("wait"),
                spec: harness::AwaitSpec {
                    promise_ids: vec![PromiseId::from_number(1)],
                    mode: harness::AwaitMode::All,
                    deadline_at_ms: None,
                },
            },
        });
        state.core_state.runs.active = Some(run);
        assert_eq!(watched(&state), [("a".to_owned(), vec![1])]);
    }

    #[test]
    fn a_restart_repeats_only_the_latest_stops() {
        let mut state = session((1..=40).map(|number| {
            let mut stopped = command(number, "a");
            stopped.status = PromiseStatus::Cancelled;
            stopped
        }));
        queue_recent_stops(&mut state);
        assert_eq!(state.pending_command_stops.len(), REPEATED_STOPS);
        assert!(state.pending_command_stops.contains_key("cmd-40"));
        assert!(state.pending_command_stops.contains_key("cmd-25"));
        assert!(!state.pending_command_stops.contains_key("cmd-24"));
    }

    #[test]
    fn stops_are_queued_for_commands_only_and_again_after_a_restart() {
        let mut stopped = command(1, "a");
        stopped.status = PromiseStatus::Cancelled;
        let mut timer = command(2, "a");
        timer.source = PromiseSource::Timer { fire_at_ms: 1 };
        timer.status = PromiseStatus::Cancelled;
        let mut state = session([stopped, timer, command(3, "a")]);
        queue_recent_stops(&mut state);
        let stop = |reason| crate::PendingCommandStop {
            environment_id: "a".to_owned(),
            reason,
        };
        assert_eq!(
            state.pending_command_stops,
            BTreeMap::from([("cmd-1".to_owned(), stop(CommandStop::Repeated))])
        );
        // A command given up just now has to stop, wherever its machine is.
        queue_stop(&mut state, &command(3, "a").source);
        assert_eq!(
            state.pending_command_stops["cmd-3"],
            stop(CommandStop::Cancelled)
        );
        // The workflow outlives its session until the machine was told.
        state.initialized = true;
        state.core_state.lifecycle.status = CoreAgentStatus::Closed;
        assert!(!wait_loop::workflow_state_is_closed_and_quiescent(&state));
        state.pending_command_stops.clear();
        assert!(wait_loop::workflow_state_is_closed_and_quiescent(&state));
    }
}
