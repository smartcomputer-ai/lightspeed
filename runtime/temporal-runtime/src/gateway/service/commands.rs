//! Commands that a program starts on a machine through the API, without a session.
//!
//! Each is a process of the daemon, like every command of an agent. The runtime
//! stores nothing about it and starts no workflow, so whoever started it has to
//! fetch the result. Names are chosen by the caller and get a prefix on the machine:
//! nobody reaches a command of an agent with them.

use std::collections::BTreeSet;

use ::environments::EnvironmentId;
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use environment_client::{ClientError, DataClient};
use environment_protocol::{
    bytes::ByteChunk,
    data::{
        exec::{
            CommandSpec, ExecInput, ExecState, ExitStatus, OutputPage, OutputStream, ReturnOn,
            StoppedBy,
        },
        process::{
            FirstRead, ProcessSignal, ReadProcessParams, ReadProcessResponse, StartProcessParams,
            TerminateProcessParams,
        },
    },
    error::{
        ErrorData, NotFoundReason, PreconditionReason, ProtocolError, ProtocolErrorKind,
        StartFailure,
    },
    ids::ProcessId,
    paths::EnvironmentPath,
};

use super::*;
use crate::{
    environment_variables::{EnvironmentVariableResolver, SecretChoice, VariableTarget},
    environments::{
        gateway::EnvironmentGatewayClientConfig,
        resolver::{EnvironmentResolveError, EnvironmentResolver, route_refusal_error},
        workspaces::gate::{FolderGate, FolderReadiness},
    },
};

/// Agents' commands have names like `cmd-…` and `proc-…`.
const PROCESS_PREFIX: &str = "api:";
const MAX_COMMAND_ID_BYTES: usize = 120;
const DEFAULT_OUTPUT_BYTES: u64 = 64 * 1024;
const USER_AGENT: &str = "lightspeed-temporal-runtime";
/// For calls that don't wait for a command.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

impl GatewayAgentApi {
    pub(super) fn environment_commands(&self) -> EnvironmentCommands {
        EnvironmentCommands {
            resolver: EnvironmentResolver::from_pg_store(self.store.clone()),
            gateway: self.environment_gateway.clone(),
            variables: EnvironmentVariableResolver::from_pg_store(
                self.store.clone(),
                self.vaults.clone(),
            ),
            folders: FolderGate::from_pg_store(&self.store),
        }
    }
}

pub(super) struct EnvironmentCommands {
    resolver: EnvironmentResolver,
    gateway: EnvironmentGatewayClientConfig,
    variables: EnvironmentVariableResolver,
    folders: FolderGate,
}

/// The names of one command.
struct Named {
    environment: EnvironmentId,
    command_id: String,
    process_id: ProcessId,
}

enum Reached {
    Machine(DataClient),
    Unavailable(EnvironmentCommandReasonView, String),
}

impl EnvironmentCommands {
    pub(super) async fn start(
        &self,
        params: EnvironmentCommandStartParams,
    ) -> Result<EnvironmentCommandView, AgentApiError> {
        let named = Named::parse(&params.environment_id, &params.command_id)?;
        check_wait(params.wait_ms)?;
        let choice = secret_choice(params.secrets.as_ref());
        let wanted = (params.max_bytes, params.wait_ms);
        let wake = params.wake;
        let start = StartProcessParams {
            process_id: named.process_id.clone(),
            command: command_spec(params)?,
            pty: None,
        };
        let client = match self.reach(&named.environment, wake).await? {
            Reached::Machine(client) => client,
            Reached::Unavailable(reason, message) => {
                return Ok(named.unavailable(reason, message));
            }
        };
        let started = self
            .start_there(&named, &client, start, &choice, wanted)
            .await;
        let _ = client.close().await;
        started
    }

    async fn start_there(
        &self,
        named: &Named,
        client: &DataClient,
        mut start: StartProcessParams,
        choice: &SecretChoice,
        (max_bytes, wait_ms): (Option<u64>, u64),
    ) -> Result<EnvironmentCommandView, AgentApiError> {
        let internal = |error: &dyn std::fmt::Display| AgentApiError::internal(error.to_string());
        let environment = &named.environment;
        let (variables, looked) = tokio::join!(
            self.variables.resolve_with(
                environment,
                VariableTarget::from(client.initialize_response()),
                &start.command.env,
                choice,
            ),
            self.folders.look(environment, None),
        );
        let missing = variables
            .map_err(|error| internal(&error))?
            .add_to_command(&mut start.command);
        let looked = looked.map_err(|error| internal(&error))?;
        let folders = match self
            .folders
            .ready(environment, None, looked)
            .await
            .map_err(|error| internal(&error))?
        {
            FolderReadiness::Ready(folders) => folders,
            FolderReadiness::NotYet(reason) => {
                return Err(AgentApiError::environment_not_ready(format!(
                    "environment {environment} is not ready yet: {reason}"
                )));
            }
            FolderReadiness::Never(reason) => {
                return Err(AgentApiError::rejected(format!(
                    "nothing can run in environment {environment}: {reason}"
                )));
            }
        };
        let limits = &client.initialize_response().limits;
        let read = FirstRead {
            max_bytes: output_budget(max_bytes, client),
            wait_ms: wait_ms.min(limits.max_wait_ms),
            return_on: ReturnOn::Exit,
        };
        let mut starts = self.folders.starts(environment, None, folders);
        let mut view = loop {
            start.command.folders = starts.required();
            match client.start_and_read_process(&start, read).await {
                Ok(page) => {
                    let mut view = named.view_of(page);
                    view.workspace_notices = starts.started().await;
                    break view;
                }
                Err(error) if is_folder_not_ready(&error) && starts.retry().await => {}
                Err(error) => return named.failed_start(error),
            }
        };
        view.missing_variables = missing
            .into_iter()
            .map(|variable| EnvironmentMissingVariableView {
                name: variable.name,
                reason: variable.reason,
            })
            .collect();
        self.save_changes(named, &mut view).await;
        Ok(view)
    }

    pub(super) async fn read(
        &self,
        params: EnvironmentCommandReadParams,
    ) -> Result<EnvironmentCommandView, AgentApiError> {
        let named = Named::parse(&params.environment_id, &params.command_id)?;
        check_wait(params.wait_ms)?;
        if params.after.is_some() && params.tail_bytes.is_some() {
            return Err(AgentApiError::invalid_request(
                "after and tailBytes exclude each other",
            ));
        }
        let client = match self.reach(&named.environment, params.wake).await? {
            Reached::Machine(client) => client,
            Reached::Unavailable(reason, message) => {
                return Ok(named.unavailable(reason, message));
            }
        };
        let request = ReadProcessParams {
            // Without a position, the daemon would go on from a cursor.
            after: params
                .after
                .or_else(|| params.tail_bytes.is_none().then_some(0)),
            tail_bytes: params.tail_bytes,
            max_bytes: output_budget(params.max_bytes, &client),
            wait_ms: params
                .wait_ms
                .min(client.initialize_response().limits.max_wait_ms),
            ..named.look()
        };
        let read = client.read_process(&request).await;
        let _ = client.close().await;
        self.answer(&named, read).await
    }

    pub(super) async fn cancel(
        &self,
        params: EnvironmentCommandCancelParams,
    ) -> Result<EnvironmentCommandView, AgentApiError> {
        let named = Named::parse(&params.environment_id, &params.command_id)?;
        let client = match self.reach(&named.environment, true).await? {
            Reached::Machine(client) => client,
            Reached::Unavailable(reason, message) => {
                return Ok(named.unavailable(reason, message));
            }
        };
        let signal = if params.force {
            ProcessSignal::Kill
        } else {
            ProcessSignal::Terminate
        };
        let stopped = client
            .terminate_process(&TerminateProcessParams {
                process_id: named.process_id.clone(),
                signal,
            })
            .await;
        let read = match stopped {
            Ok(_) => client.read_process(&named.look()).await,
            Err(error) => Err(error),
        };
        let _ = client.close().await;
        self.answer(&named, read).await
    }

    async fn answer(
        &self,
        named: &Named,
        read: Result<ReadProcessResponse, ClientError>,
    ) -> Result<EnvironmentCommandView, AgentApiError> {
        match read {
            Ok(page) => {
                let mut view = named.view_of(page);
                self.save_changes(named, &mut view).await;
                Ok(view)
            }
            Err(error) => match named.lost_with(&error) {
                Some(view) => Ok(view),
                None => Err(map_client_error(error)),
            },
        }
    }

    /// The end of a command is only said once its changes are in the workspaces.
    async fn save_changes(&self, named: &Named, view: &mut EnvironmentCommandView) {
        if view.status != EnvironmentCommandStatusView::Exited {
            return;
        }
        match self.folders.save(&named.environment).await {
            Ok(late) => view
                .workspace_notices
                .extend(late.into_iter().map(|workspace| {
                    format!(
                        "The changes on the machine are not in the connected workspace {workspace} yet. They are synced as soon as that works."
                    )
                })),
            Err(error) => {
                tracing::warn!(environment_id = %named.environment, %error, "could not sync the connected workspaces after a command");
                view.workspace_notices.push(
                    "It could not be checked whether the changes on the machine are in its connected workspaces."
                        .to_owned(),
                );
            }
        }
    }

    /// A connection to the machine. With `wake`, one that is powered down wakes up,
    /// which is `environmentNotReady` until it is there.
    async fn reach(
        &self,
        environment: &EnvironmentId,
        wake: bool,
    ) -> Result<Reached, AgentApiError> {
        let refused = |error: EnvironmentResolveError| match error {
            EnvironmentResolveError::Away { .. } => Ok(Reached::Unavailable(
                EnvironmentCommandReasonView::Away,
                error.to_string(),
            )),
            error => Err(environments::map_environment_resolve_error(error)),
        };
        let record = match self
            .resolver
            .resolve_for_connection(environment, now_ms()?)
            .await
        {
            Ok(record) => record,
            Err(error) => return refused(error),
        };
        let options = if wake {
            self.gateway.connect_options(USER_AGENT)
        } else {
            self.gateway.no_wake_connect_options(USER_AGENT)
        };
        let endpoint = self
            .gateway
            .endpoint_for(self.resolver.universe_id(), &record);
        let dialed = DataClient::connect_initialized(
            &endpoint,
            options.with_request_timeout(REQUEST_TIMEOUT),
        )
        .await;
        match dialed {
            Ok((client, initialized)) => {
                if initialized.capabilities.process.is_some() {
                    return Ok(Reached::Machine(client));
                }
                let _ = client.close().await;
                Err(AgentApiError::rejected(format!(
                    "environment {environment} runs no commands"
                )))
            }
            // Only a dial that may not wake the machine is refused for its sleep.
            Err(ClientError::UpgradeRejected { status: 412, .. }) if !wake => {
                Ok(Reached::Unavailable(
                    EnvironmentCommandReasonView::Asleep,
                    format!("environment {environment} is asleep"),
                ))
            }
            Err(error) => match route_refusal_error(&record, &error) {
                Some(refusal) => refused(refusal),
                None => Err(map_client_error(error)),
            },
        }
    }
}

impl Named {
    fn parse(environment_id: &str, command_id: &str) -> Result<Self, AgentApiError> {
        let environment = EnvironmentId::try_new(environment_id).map_err(|error| {
            AgentApiError::invalid_request(format!("invalid environmentId: {error}"))
        })?;
        if command_id.len() > MAX_COMMAND_ID_BYTES {
            return Err(AgentApiError::invalid_request(format!(
                "commandId must be at most {MAX_COMMAND_ID_BYTES} bytes"
            )));
        }
        // The prefix must not make an ID valid that is none on its own.
        environment_protocol::ids::validate_general_id("commandId", command_id)
            .map_err(|error| AgentApiError::invalid_request(error.to_string()))?;
        let process_id = ProcessId::new(format!("{PROCESS_PREFIX}{command_id}"))
            .map_err(|error| AgentApiError::invalid_request(error.to_string()))?;
        Ok(Self {
            environment,
            command_id: command_id.to_owned(),
            process_id,
        })
    }

    /// A read of the state alone.
    fn look(&self) -> ReadProcessParams {
        ReadProcessParams {
            process_id: self.process_id.clone(),
            after: Some(0),
            tail_bytes: None,
            ack: None,
            series_id: None,
            max_bytes: 0,
            wait_ms: 0,
            return_on: ReturnOn::Exit,
        }
    }

    fn view(&self, status: EnvironmentCommandStatusView) -> EnvironmentCommandView {
        EnvironmentCommandView {
            environment_id: self.environment.to_string(),
            command_id: self.command_id.clone(),
            status,
            exit: None,
            stopped_by: None,
            reason: None,
            message: None,
            output: None,
            left_running: false,
            missing_variables: Vec::new(),
            workspace_notices: Vec::new(),
        }
    }

    fn without_result(
        &self,
        status: EnvironmentCommandStatusView,
        reason: Option<EnvironmentCommandReasonView>,
        message: String,
    ) -> EnvironmentCommandView {
        EnvironmentCommandView {
            reason,
            message: Some(message),
            ..self.view(status)
        }
    }

    fn unavailable(
        &self,
        reason: EnvironmentCommandReasonView,
        message: String,
    ) -> EnvironmentCommandView {
        self.without_result(
            EnvironmentCommandStatusView::Unavailable,
            Some(reason),
            message,
        )
    }

    fn view_of(&self, page: ReadProcessResponse) -> EnvironmentCommandView {
        let message = page.error.map(|error| error.message);
        if page.state == ExecState::Exited && page.exit.is_none() {
            return self.without_result(
                EnvironmentCommandStatusView::Lost,
                None,
                message.unwrap_or_else(|| "the machine does not know how it ended".to_owned()),
            );
        }
        EnvironmentCommandView {
            exit: page.exit.map(exit_view),
            stopped_by: page.stopped_by.map(|by| match by {
                StoppedBy::Timeout => EnvironmentCommandStoppedByView::Timeout,
                StoppedBy::Terminate => EnvironmentCommandStoppedByView::Cancel,
                StoppedBy::Kill => EnvironmentCommandStoppedByView::ForcedCancel,
            }),
            message,
            output: Some(output_view(page.output)),
            left_running: page.leftovers.is_some(),
            ..self.view(match page.state {
                ExecState::Running => EnvironmentCommandStatusView::Running,
                ExecState::Exited => EnvironmentCommandStatusView::Exited,
            })
        }
    }

    fn failed_start(&self, error: ClientError) -> Result<EnvironmentCommandView, AgentApiError> {
        if let Some(lost) = self.lost_with(&error) {
            return Ok(lost);
        }
        if error.is_connection_lost() || matches!(error, ClientError::DeadlineExceeded { .. }) {
            return Err(AgentApiError::operation_pending(
                "the machine did not confirm the command; repeat the request with the same commandId",
            ));
        }
        match error.protocol_error() {
            Some(ProtocolError {
                data: ErrorData::ProcessFailed { reason },
                message,
            }) => Ok(self.without_result(
                EnvironmentCommandStatusView::NotStarted,
                match reason {
                    Some(StartFailure::CommandNotFound) => {
                        Some(EnvironmentCommandReasonView::CommandNotFound)
                    }
                    Some(StartFailure::NotExecutable) => {
                        Some(EnvironmentCommandReasonView::NotExecutable)
                    }
                    Some(StartFailure::WorkingDirectory) => {
                        Some(EnvironmentCommandReasonView::WorkingDirectory)
                    }
                    Some(StartFailure::Unknown) | None => None,
                },
                message.clone(),
            )),
            Some(error) if error.kind() == ProtocolErrorKind::AlreadyExists => {
                Err(AgentApiError::conflict(format!(
                    "commandId {} is in use by another command",
                    self.command_id
                )))
            }
            _ => Err(map_client_error(error)),
        }
    }

    /// The daemon knows the command and can no longer say how it ended.
    fn lost_with(&self, error: &ClientError) -> Option<EnvironmentCommandView> {
        let error = error.protocol_error()?;
        let ErrorData::NotFound {
            reason: Some(reason),
        } = &error.data
        else {
            return None;
        };
        Some(
            self.without_result(
                EnvironmentCommandStatusView::Lost,
                match reason {
                    NotFoundReason::Expired => Some(EnvironmentCommandReasonView::Expired),
                    NotFoundReason::DaemonRestarted => {
                        Some(EnvironmentCommandReasonView::DaemonRestarted)
                    }
                    _ => None,
                },
                match reason {
                    NotFoundReason::Expired => "the result was not fetched in time",
                    NotFoundReason::DaemonRestarted => {
                        "the daemon was restarted, and nobody knows how the command ended"
                    }
                    _ => "the machine no longer knows how the command ended",
                }
                .to_owned(),
            ),
        )
    }
}

fn check_wait(wait_ms: u64) -> Result<(), AgentApiError> {
    if wait_ms > MAX_COMMAND_WAIT_MS {
        return Err(AgentApiError::invalid_request(format!(
            "waitMs must be at most {MAX_COMMAND_WAIT_MS}; wait again with another read"
        )));
    }
    Ok(())
}

fn output_budget(max_bytes: Option<u64>, client: &DataClient) -> u64 {
    let ceiling = client.initialize_response().limits.process.max_read_bytes;
    max_bytes.unwrap_or(DEFAULT_OUTPUT_BYTES).min(ceiling)
}

fn secret_choice(secrets: Option<&EnvironmentCommandSecrets>) -> SecretChoice {
    match secrets {
        None | Some(EnvironmentCommandSecrets::Set(EnvironmentCommandSecretSet::All)) => {
            SecretChoice::All
        }
        Some(EnvironmentCommandSecrets::Set(EnvironmentCommandSecretSet::None)) => {
            SecretChoice::Only(BTreeSet::new())
        }
        Some(EnvironmentCommandSecrets::Names(names)) => {
            SecretChoice::Only(names.iter().cloned().collect())
        }
    }
}

/// The command without what it gets from its environment.
fn command_spec(params: EnvironmentCommandStartParams) -> Result<CommandSpec, AgentApiError> {
    if params.argv.first().is_none_or(String::is_empty) {
        return Err(AgentApiError::invalid_request("argv must name a program"));
    }
    Ok(CommandSpec {
        argv: params.argv,
        cwd: params
            .cwd
            .map(EnvironmentPath::new)
            .transpose()
            .map_err(|error| AgentApiError::invalid_request(format!("invalid cwd: {error}")))?,
        env: params.env,
        secret_env: BTreeMap::new(),
        secret_files: None,
        input: match params.stdin {
            Some(stdin) => ExecInput::Bytes {
                data: ByteChunk::from(stdin.into_bytes()),
            },
            None => ExecInput::None {},
        },
        timeout_ms: params.timeout_ms,
        folders: Vec::new(),
    })
}

fn exit_view(exit: ExitStatus) -> EnvironmentCommandExitView {
    match exit {
        ExitStatus::Code { code } => EnvironmentCommandExitView::Code { code },
        ExitStatus::Signal {
            signal,
            core_dumped,
        } => EnvironmentCommandExitView::Signal {
            signal: signal.to_string(),
            core_dumped,
        },
    }
}

fn output_view(output: OutputPage) -> EnvironmentCommandOutputView {
    EnvironmentCommandOutputView {
        chunks: output
            .chunks
            .into_iter()
            .map(|chunk| EnvironmentCommandOutputChunkView {
                offset: chunk.offset,
                stream: match chunk.stream {
                    OutputStream::Stderr => EnvironmentCommandOutputStreamView::Stderr,
                    OutputStream::Stdout | OutputStream::Pty => {
                        EnvironmentCommandOutputStreamView::Stdout
                    }
                },
                data_base64: BASE64.encode(chunk.data.as_slice()),
            })
            .collect(),
        next: output.next,
        end: output.end,
        gaps: output
            .gaps
            .into_iter()
            .map(|gap| EnvironmentCommandOutputGapView {
                offset: gap.offset,
                omitted_bytes: gap.omitted_bytes,
            })
            .collect(),
    }
}

fn is_folder_not_ready(error: &ClientError) -> bool {
    error.protocol_error().is_some_and(|error| {
        matches!(
            error.data,
            ErrorData::FailedPrecondition {
                reason: PreconditionReason::FolderNotReady
            }
        )
    })
}

fn map_client_error(error: ClientError) -> AgentApiError {
    let message = error.to_string();
    match error.protocol_kind() {
        Some(ProtocolErrorKind::InvalidParams | ProtocolErrorKind::InvalidRequest) => {
            AgentApiError::invalid_request(message)
        }
        Some(ProtocolErrorKind::NotFound) => {
            AgentApiError::not_found("the machine does not know this command")
        }
        Some(
            ProtocolErrorKind::FailedPrecondition
            | ProtocolErrorKind::CapabilityUnavailable
            | ProtocolErrorKind::PermissionDenied
            | ProtocolErrorKind::VersionMismatch,
        ) => AgentApiError::rejected(message),
        _ if error.is_retryable()
            || error.is_connection_lost()
            || matches!(error, ClientError::DeadlineExceeded { .. }) =>
        {
            AgentApiError::environment_not_ready(format!(
                "the environment cannot be reached ({message}); retry with backoff"
            ))
        }
        _ => match error {
            ClientError::WrongPlane { .. }
            | ClientError::Configuration { .. }
            | ClientError::VersionMismatch { .. } => AgentApiError::rejected(message),
            _ => AgentApiError::internal(message),
        },
    }
}

#[cfg(test)]
mod tests;
