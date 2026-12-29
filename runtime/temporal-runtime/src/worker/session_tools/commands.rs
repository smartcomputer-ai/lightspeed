//! Commands that outlive the call that started them: finding the one a call names,
//! waiting for their end, and stopping them.

use std::time::Duration;

use environment_client::ClientError;
use environment_protocol::{
    data::process::{ProcessSignal, ProcessWaitEntry, TerminateProcessParams, WaitProcessesParams},
    error::{ErrorData, NotFoundReason, ProtocolError, ProtocolErrorKind},
    ids::ProcessId,
    limits::MAX_WAIT_PROCESSES,
};
use harness::{PromiseResolution, PromiseStatus, SessionCommand, promise_settle_effect};
use temporal_workflow::{
    CommandStop, EndedCommand, StopCommandActivityRequest, WatchCommandsActivityRequest,
    WatchCommandsActivityResult, WatchedCommand,
};
use tokio::time::Instant;
use tools::{
    builtin::{command_payload, command_payload_text, command_summary},
    environment::CommandCall,
    environment_protocol::RemoteEnvironmentConnection,
};

use super::*;
use crate::environments::{connections::ConnectionLease, resolver::EnvironmentResolveError};

/// Output kept with the result of a command, as much as a command tool shows.
const RESULT_OUTPUT_BYTES: u64 = 40_000;
/// Longest single request to a machine, so that a wait notices in time when its
/// environment is closed.
const MAX_SINGLE_WAIT: Duration = Duration::from_secs(60);
/// Pause before asking again when a machine cannot answer.
const UNREACHABLE_PAUSE: Duration = Duration::from_secs(5);
/// The same for a machine that was seen asleep, because every question goes to its
/// provider.
const ASLEEP_PAUSE: Duration = Duration::from_secs(30);
/// How long a command may still turn up after its call was given up. The worker hears
/// of that with its next heartbeat, and starts nothing after it.
const LATE_START: Duration =
    Duration::from_secs(temporal_workflow::ACTIVITY_CANCELLATION_HEARTBEAT_TIMEOUT.as_secs() + 5);
const LATE_START_PAUSE: Duration = Duration::from_secs(1);
/// Pause between looks at more commands than one request can name.
const CROWDED_PAUSE: Duration = Duration::from_secs(2);

/// What a call that names a running command turned out to be about.
pub(super) enum NamedCommand {
    /// On the session's machine.
    Running(CommandCall),
    /// It has ended, or there is no such command: this is the call's result.
    Answered(ToolInvocationResult),
}

impl SessionTools {
    pub(super) async fn named_command(
        &self,
        call: &harness::ToolInvocationRequest,
        machine: Option<&harness::SessionEnvironment>,
    ) -> Result<NamedCommand, CoreAgentIoError> {
        let arguments = match self.read_tool_args::<serde_json::Value>(call).await? {
            Ok(arguments) => arguments,
            Err(failed) => return Ok(NamedCommand::Answered(failed)),
        };
        let command = match tools::commands::referenced_command(&arguments, &call.commands) {
            Ok(command) => command,
            Err(message) => {
                return failed_result(self.blobs.as_ref(), call.call_id.clone(), message)
                    .await
                    .map(NamedCommand::Answered);
            }
        };
        if command.status == PromiseStatus::Pending {
            let runs_on = command.environment_id.as_str();
            if machine.is_none_or(|machine| machine.environment_id != runs_on) {
                let message = format!(
                    "This session has moved, and `{}` still runs on its former environment \
                     {runs_on}. From here, its output cannot be read and nothing can be typed \
                     into it. Its result arrives when it ends, and it can be cancelled with its \
                     promise {}.",
                    command.command, command.promise_id
                );
                return failed_result(self.blobs.as_ref(), call.call_id.clone(), message)
                    .await
                    .map(NamedCommand::Answered);
            }
            return Ok(NamedCommand::Running(CommandCall {
                process_id: command.process_id.clone(),
                promise_id: command.promise_id.clone(),
            }));
        }
        self.ended_command(call, command)
            .await
            .map(NamedCommand::Answered)
    }

    /// The stored end of a command, for a call that comes after it.
    async fn ended_command(
        &self,
        call: &harness::ToolInvocationRequest,
        command: &SessionCommand,
    ) -> Result<ToolInvocationResult, CoreAgentIoError> {
        let summary = command.summary.clone().unwrap_or_default();
        if let Some(payload_ref) = &command.payload_ref {
            let payload = self
                .blobs
                .read_bytes(payload_ref)
                .await
                .map_err(map_blob_error)?;
            let visible = command_payload_text(&payload)
                .unwrap_or_else(|| String::from_utf8_lossy(&payload).into_owned());
            let visible_ref = self
                .blobs
                .put_bytes(visible.into_bytes())
                .await
                .map_err(map_blob_error)?;
            return Ok(ToolInvocationResult {
                output_ref: Some(payload_ref.clone()),
                model_visible_context_entries: vec![
                    ToolInvocationResult::tool_result_context_entry(
                        &call.call_id,
                        ToolCallStatus::Succeeded,
                        visible_ref,
                    ),
                ],
                effects: vec![promise_settle_effect(
                    &command.promise_id,
                    payload_ref.clone(),
                    summary,
                )],
                attachments: Vec::new(),
                duration_ms: None,
                output_bytes: None,
                truncated: false,
                call_id: call.call_id.clone(),
                status: ToolCallStatus::Succeeded,
                error_ref: None,
            });
        }
        let reason = match &command.error_ref {
            Some(error_ref) => String::from_utf8_lossy(
                &self
                    .blobs
                    .read_bytes(error_ref)
                    .await
                    .map_err(map_blob_error)?,
            )
            .into_owned(),
            None => format!("{} `{}` was stopped", command.promise_id, command.command),
        };
        let mut result = failed_result(self.blobs.as_ref(), call.call_id.clone(), reason).await?;
        if let Some(error_ref) = &command.error_ref {
            result.effects.push(promise_settle_effect(
                &command.promise_id,
                error_ref.clone(),
                summary,
            ));
        }
        Ok(result)
    }

    /// Wait until one of the commands has ended, and keep the results of those that
    /// did. A machine that is asleep, away or unreachable is waited for and not woken:
    /// its commands stand still or go on without us.
    pub async fn watch_commands(
        &self,
        request: WatchCommandsActivityRequest,
        window: Duration,
    ) -> Result<WatchCommandsActivityResult, CoreAgentIoError> {
        let environment_id =
            EnvironmentId::try_new(request.environment_id.clone()).map_err(io_error)?;
        let deadline = Instant::now() + window;
        loop {
            if Instant::now() >= deadline {
                return Ok(WatchCommandsActivityResult::default());
            }
            let connection = match self.connect_without_waking(&environment_id).await? {
                Reached::Connected(connection) => connection,
                Reached::Asleep => {
                    pause(ASLEEP_PAUSE, deadline).await;
                    continue;
                }
                Reached::Unreachable => {
                    pause(UNREACHABLE_PAUSE, deadline).await;
                    continue;
                }
                Reached::Gone(message) => {
                    return self.lost_commands(request.commands, &message).await;
                }
            };
            let entries = match ended_entries(&connection, &request.commands, deadline).await {
                Ok(entries) if entries.is_empty() => continue,
                Ok(entries) => entries,
                Err(error) => {
                    tracing::debug!(
                        environment_id = environment_id.as_str(),
                        error = %error,
                        "watching commands lost its machine"
                    );
                    pause(UNREACHABLE_PAUSE, deadline).await;
                    continue;
                }
            };
            match self
                .collect_ended(&connection, &request.commands, entries)
                .await?
            {
                Some(result) => return Ok(result),
                None => pause(UNREACHABLE_PAUSE, deadline).await,
            }
        }
    }

    /// Stop a command. Whatever cannot run any more counts as stopped.
    pub async fn stop_command(
        &self,
        request: StopCommandActivityRequest,
    ) -> Result<(), CoreAgentIoError> {
        let environment_id = EnvironmentId::try_new(request.environment_id).map_err(io_error)?;
        let terminate = TerminateProcessParams {
            process_id: ProcessId::new(request.process_id).map_err(io_error)?,
            signal: ProcessSignal::Terminate,
        };
        let Some(connection) = self
            .connect_to_stop(&environment_id, request.reason)
            .await?
        else {
            return Ok(());
        };
        let late_start = Instant::now() + LATE_START;
        loop {
            match connection.client().terminate_process(&terminate).await {
                Ok(_) => return Ok(()),
                Err(error) if error.protocol_kind() == Some(ProtocolErrorKind::NotFound) => {
                    if request.reason != CommandStop::CallGivenUp || Instant::now() >= late_start {
                        return Ok(());
                    }
                    tokio::time::sleep(LATE_START_PAUSE).await;
                }
                Err(error) => return Err(retryable(error)),
            }
        }
    }

    /// `None` when nothing can be running there any more, or when it isn't worth waking
    /// the machine to find out.
    async fn connect_to_stop(
        &self,
        environment_id: &EnvironmentId,
        reason: CommandStop,
    ) -> Result<Option<ConnectionLease>, CoreAgentIoError> {
        if reason == CommandStop::Cancelled {
            return match self
                .connect_to_command(environment_id, DialPower::Wake)
                .await?
            {
                Ok(connection) => Ok(Some(connection)),
                Err(RuntimeEnvironmentError::Refused(
                    EnvironmentResolveError::Closed { .. }
                    | EnvironmentResolveError::Failed { .. }
                    | EnvironmentResolveError::Store(EnvironmentRegistryError::NotFound { .. }),
                )) => Ok(None),
                Err(error) => Err(retryable(error)),
            };
        }
        match self.connect_without_waking(environment_id).await? {
            Reached::Connected(connection) => Ok(Some(connection)),
            Reached::Gone(_) => Ok(None),
            Reached::Asleep => Ok(None),
            Reached::Unreachable if reason == CommandStop::Repeated => Ok(None),
            Reached::Unreachable => Err(retryable("the environment cannot be reached")),
        }
    }

    async fn connect_without_waking(
        &self,
        environment_id: &EnvironmentId,
    ) -> Result<Reached, CoreAgentIoError> {
        let resolver = self.command_resolver()?;
        let record = match resolver.read(environment_id).await {
            Ok(record) => record,
            Err(EnvironmentResolveError::Store(EnvironmentRegistryError::NotFound { .. })) => {
                return Ok(Reached::Gone("its environment no longer exists".to_owned()));
            }
            Err(error) => return Err(retryable(error)),
        };
        use environments::EnvironmentDisplayStatus as Status;
        let never_returns = record.registered().is_some_and(|source| {
            source.identity_mode == environments::RegisteredIdentityMode::Ephemeral
        });
        match record.display_status() {
            Status::Away if never_returns => {
                Ok(Reached::Gone("its environment is gone".to_owned()))
            }
            Status::Closing | Status::Closed => {
                self.connections.forget(environment_id.as_str());
                Ok(Reached::Gone("its environment was closed".to_owned()))
            }
            Status::Failed => {
                self.connections.forget(environment_id.as_str());
                Ok(Reached::Gone("its environment failed".to_owned()))
            }
            // What was last seen of the power can be minutes old in both directions, so
            // an open connection or the route decides whether the machine is awake.
            Status::Ready
            | Status::Paused
            | Status::Suspended
            | Status::Stopped
            | Status::Unknown
            | Status::Provisioning
            | Status::Away => Ok(
                match self
                    .connect_to_command(environment_id, DialPower::Leave)
                    .await?
                {
                    Ok(connection) => Reached::Connected(connection),
                    Err(RuntimeEnvironmentError::Refused(EnvironmentResolveError::Closed {
                        ..
                    })) => Reached::Gone("its environment was closed".to_owned()),
                    Err(RuntimeEnvironmentError::Asleep) => Reached::Asleep,
                    Err(_) if asleep_since_ms(&record).is_some() => Reached::Asleep,
                    Err(_) => Reached::Unreachable,
                },
            ),
        }
    }

    async fn connect_to_command(
        &self,
        environment_id: &EnvironmentId,
        power: DialPower,
    ) -> Result<Result<ConnectionLease, RuntimeEnvironmentError>, CoreAgentIoError> {
        let now = i64::try_from(now_unix_ms()?).map_err(io_error)?;
        let record = match self
            .command_resolver()?
            .resolve_for_connection(environment_id, now)
            .await
        {
            Ok(record) => record,
            Err(error) => return Ok(Err(RuntimeEnvironmentError::Refused(error))),
        };
        Ok(self.connection_to(&record, power).await)
    }

    fn command_resolver(
        &self,
    ) -> Result<&crate::environments::resolver::EnvironmentResolver, CoreAgentIoError> {
        self.environment_resolver
            .as_ref()
            .ok_or_else(|| io_error("environment resolver is not configured on this worker"))
    }

    /// Store the results of the commands that `entries` report. `None` when the
    /// machine was lost while reading them.
    async fn collect_ended(
        &self,
        connection: &ConnectionLease,
        commands: &[WatchedCommand],
        entries: Vec<ProcessWaitEntry>,
    ) -> Result<Option<WatchCommandsActivityResult>, CoreAgentIoError> {
        let Some(executor) =
            RemoteEnvironmentConnection::new(connection.client().clone()).process_executor()
        else {
            return Err(io_error("the environment no longer runs commands"));
        };
        let mut ended = Vec::new();
        for entry in entries {
            let process_id = entry.process_id();
            let Some(command) = commands
                .iter()
                .find(|command| command.process_id == process_id.as_str())
            else {
                continue;
            };
            let read = match &entry {
                ProcessWaitEntry::Running { .. } => continue,
                ProcessWaitEntry::Error { error, .. } => Err(error.clone()),
                ProcessWaitEntry::Exited { .. } => {
                    match executor
                        .finished_output(process_id, RESULT_OUTPUT_BYTES)
                        .await
                    {
                        Ok(Some(output)) => Ok(output),
                        Ok(None) => continue,
                        Err(ClientError::Protocol(error)) => Err(error),
                        Err(_) => return Ok(None),
                    }
                }
            };
            let resolution = match read {
                Ok(output) => {
                    let summary = command_summary(&output);
                    let payload_ref = self
                        .blobs
                        .put_bytes(command_payload(output).map_err(io_error)?)
                        .await
                        .map_err(|error| retryable(map_blob_error(error)))?;
                    PromiseResolution::Resolved {
                        payload_ref: Some(payload_ref),
                        summary: Some(summary),
                    }
                }
                Err(error) => self.lost(&lost_reason(&error)).await?,
            };
            ended.push(EndedCommand {
                promise_id: command.promise_id.clone(),
                resolution,
            });
        }
        Ok((!ended.is_empty()).then_some(WatchCommandsActivityResult { ended }))
    }

    async fn lost_commands(
        &self,
        commands: Vec<WatchedCommand>,
        reason: &str,
    ) -> Result<WatchCommandsActivityResult, CoreAgentIoError> {
        let resolution = self.lost(reason).await?;
        Ok(WatchCommandsActivityResult {
            ended: commands
                .into_iter()
                .map(|command| EndedCommand {
                    promise_id: command.promise_id,
                    resolution: resolution.clone(),
                })
                .collect(),
        })
    }

    /// A command whose end nobody saw never counts as a success.
    async fn lost(&self, reason: &str) -> Result<PromiseResolution, CoreAgentIoError> {
        let error_ref = self
            .blobs
            .put_bytes(format!("The result of this command is lost: {reason}.").into_bytes())
            .await
            .map_err(|error| retryable(map_blob_error(error)))?;
        Ok(PromiseResolution::Failed {
            error_ref: Some(error_ref),
            summary: Some(format!("ended without a result: {reason}")),
        })
    }
}

enum Reached {
    Connected(ConnectionLease),
    Asleep,
    Unreachable,
    Gone(String),
}

fn retryable(error: impl std::fmt::Display) -> CoreAgentIoError {
    CoreAgentIoError::Retryable {
        message: error.to_string(),
        retry_after: None,
    }
}

async fn pause(duration: Duration, deadline: Instant) {
    tokio::time::sleep_until((Instant::now() + duration).min(deadline)).await;
}

/// Entries of commands that no longer run; empty when the wait is over. Waiting does
/// not read, so the output stays for whoever reads it next.
async fn ended_entries(
    connection: &ConnectionLease,
    commands: &[WatchedCommand],
    deadline: Instant,
) -> Result<Vec<ProcessWaitEntry>, ClientError> {
    let client = connection.client();
    let longest =
        Duration::from_millis(client.initialize_response().limits.max_wait_ms).min(MAX_SINGLE_WAIT);
    let crowded = commands.len() > MAX_WAIT_PROCESSES as usize;
    let wait = if crowded {
        Duration::ZERO
    } else {
        longest.min(deadline.saturating_duration_since(Instant::now()))
    };
    let mut ended = Vec::new();
    for chunk in commands.chunks(MAX_WAIT_PROCESSES as usize) {
        let process_ids = chunk
            .iter()
            .filter_map(|command| ProcessId::new(command.process_id.clone()).ok())
            .collect::<Vec<_>>();
        if process_ids.is_empty() {
            continue;
        }
        let response = client
            .wait_processes(&WaitProcessesParams {
                process_ids,
                wait_ms: wait.as_millis() as u64,
            })
            .await?;
        ended.extend(
            response
                .processes
                .into_iter()
                .filter(|entry| !entry.is_running()),
        );
    }
    if ended.is_empty() && crowded {
        pause(CROWDED_PAUSE, deadline).await;
    }
    Ok(ended)
}

fn lost_reason(error: &ProtocolError) -> String {
    match &error.data {
        ErrorData::NotFound {
            reason: Some(NotFoundReason::DaemonRestarted),
        } => "the environment restarted while it was running, and it was stopped".to_owned(),
        ErrorData::NotFound {
            reason: Some(NotFoundReason::Expired),
        } => "it ended long ago, and the environment did not keep its output".to_owned(),
        ErrorData::NotFound { .. } => "the environment does not know it".to_owned(),
        _ => error.message.clone(),
    }
}

#[cfg(test)]
pub(in crate::worker) mod tests;
