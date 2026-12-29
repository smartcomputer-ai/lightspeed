//! MCP servers that run on a session's environment.
//!
//! An environment's operator installs stdio MCP servers on the machine, and
//! the environment daemon supervises them. This module speaks MCP to such a
//! server through the daemon's `server/*` methods.
//!
//! One server process serves one session and keeps its state, such as an
//! open browser page, between calls. Nothing here holds a connection or a
//! process across calls: every call is one stateless exchange that any
//! worker can run.
//!
//! - **Start.** A keyed start with the session and its directory as key returns
//!   the live process there or starts its next generation. The daemon stops a process
//!   after [`IDLE_STOP`] without use.
//! - **Initialize.** Every call sends the MCP `initialize` request and the
//!   `initialized` notification under fixed operation ids. The daemon writes
//!   each once per process and answers every other sender with the receipt,
//!   so concurrent first calls need no coordination.
//! - **Call.** The request carries the tool call's identity as its JSON-RPC
//!   id and operation id. Its receipt names the journal position to read
//!   from, and the reply is the journal line with that id.
//!
//! A process keeps the variables it was started with. One that cannot be
//! delivered is left out, and the call that meets the new process says so.
//!
//! A call that is repeated after its process was replaced is answered from
//! the earlier process's receipt and journal. It is never written to the new
//! process, where it would run a second time.
//!
//! Tools are named `<server>__<tool>`, so the model sees the environment as
//! one MCP server whose tools say which installed server they run on.

use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, Mutex as StdMutex},
    time::{Duration, Instant},
};

use async_trait::async_trait;
use environment_client::{ClientError, DataClient};
use environment_protocol::{
    bytes::ByteChunk,
    data::{
        handshake::InitializeResponse,
        server::{
            JournalRelease, KeyedServerInstance, ReadServerParams, ReadServerResponse,
            SendServerParams, SendServerResponse, ServerInstanceSelection, ServerInstanceState,
            ServerJournalEntry, ServerMessage, ServerSendOutcome, StartServerParams,
            StartServerResponse,
        },
    },
    error::{ErrorData, PreconditionReason},
    ids::{ServerDriverId, ServerInstanceId, ServerKey, ServerName, ServerOperationId},
    paths::EnvironmentPath,
};
use environments::{CommandFolders, EnvironmentRegistryError};
use harness::{ENVIRONMENT_MCP_TOOL_SEPARATOR, RemoteMcpEnvironment, SessionId};
use llm_runtime::RuntimeMcpTool;
use rmcp::model::{CallToolResult, ListToolsResult};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;
use tools::environment::variables::MissingVariable;

use crate::{
    environment_variables::{
        EnvironmentVariableResolver, ResolvedVariables, VariableTarget, missing_suffix,
    },
    environments::{
        gateway::EnvironmentGatewayClientConfig,
        resolver::EnvironmentResolver,
        workspaces::gate::{FolderGate, FolderReadiness},
    },
    gateway::service::mcp_discovery::project_tool,
};

/// The driver of an MCP server in an environment's handshake.
const MCP_DRIVER: &str = "mcp";
const MCP_PROTOCOL_VERSION: &str = "2025-06-18";

/// How long a session's server process stays after its last use, matching
/// an external agent whose conversation cannot be loaded again. The daemon
/// may advertise a smaller ceiling.
pub(crate) const IDLE_STOP: Duration = Duration::from_secs(15 * 60);
/// How long a tool call waits for its reply. It stays inside the deadline
/// of a remote tool call, so the call can report what it knows.
const CALL_BUDGET: Duration = Duration::from_secs(100);
/// How long a tool listing waits for one page.
const LIST_BUDGET: Duration = Duration::from_secs(30);
/// The longest single journal read, well inside the connection's request
/// timeout.
const READ_WAIT: Duration = Duration::from_secs(20);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(45);
/// How long a start waits for another caller's launch of the same process.
const START_WAIT: Duration = Duration::from_secs(15);
const TOOL_LIST_TTL: Duration = crate::worker::mcp::MCP_INVENTORY_CACHE_TTL;

/// A failure the model may read. It never carries a launch definition, a
/// credential or the server's stderr.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct EnvironmentMcpError {
    pub message: String,
    /// The environment may answer a later attempt: it is waking or its
    /// daemon is reconnecting.
    pub transient: bool,
    /// The variables that the failed process was started without. The
    /// message names them already.
    missing: Vec<MissingVariable>,
}

impl EnvironmentMcpError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            transient: false,
            missing: Vec::new(),
        }
    }

    fn transient(message: impl Into<String>) -> Self {
        Self {
            transient: true,
            ..Self::new(message)
        }
    }

    /// Names the variables that the failed process was started without. They
    /// may well be the reason.
    fn without(mut self, missing: Vec<MissingVariable>) -> Self {
        self.message.push_str(&missing_suffix(&missing));
        self.missing = missing;
        self
    }
}

impl std::fmt::Display for EnvironmentMcpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// The daemon methods this module needs, on one environment.
#[async_trait]
pub(crate) trait ServerChannel: Send + Sync {
    fn handshake(&self) -> &InitializeResponse;
    async fn start(&self, params: &StartServerParams) -> Result<StartServerResponse, ClientError>;
    async fn send(&self, params: &SendServerParams) -> Result<SendServerResponse, ClientError>;
    async fn read(&self, params: &ReadServerParams) -> Result<ReadServerResponse, ClientError>;
}

#[async_trait]
impl ServerChannel for DataClient {
    fn handshake(&self) -> &InitializeResponse {
        self.initialize_response()
    }

    async fn start(&self, params: &StartServerParams) -> Result<StartServerResponse, ClientError> {
        self.start_server(params).await
    }

    async fn send(&self, params: &SendServerParams) -> Result<SendServerResponse, ClientError> {
        self.send_server(params).await
    }

    async fn read(&self, params: &ReadServerParams) -> Result<ReadServerResponse, ClientError> {
        self.read_server(params).await
    }
}

/// Opens a channel to an environment.
#[async_trait]
pub(crate) trait EnvironmentDialer: Send + Sync {
    async fn dial(
        &self,
        environment_id: &harness::EnvironmentId,
    ) -> Result<Arc<dyn ServerChannel>, EnvironmentMcpError>;
}

/// Dials an environment's daemon over the worker route, as other
/// environment activities do. The dial wakes a powered-down environment.
pub(crate) struct GatewayDialer {
    pub resolver: EnvironmentResolver,
    pub gateway: EnvironmentGatewayClientConfig,
    pub universe_id: uuid::Uuid,
}

#[async_trait]
impl EnvironmentDialer for GatewayDialer {
    async fn dial(
        &self,
        environment_id: &harness::EnvironmentId,
    ) -> Result<Arc<dyn ServerChannel>, EnvironmentMcpError> {
        use crate::environments::resolver::EnvironmentResolveError;

        let id = environments::EnvironmentId::try_new(environment_id.as_str())
            .map_err(|_| EnvironmentMcpError::new("the environment's id is invalid"))?;
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| {
                i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
            });
        let record = self
            .resolver
            .resolve_for_connection(&id, now_ms)
            .await
            .map_err(|error| match error {
                EnvironmentResolveError::NotReady { .. }
                | EnvironmentResolveError::Unreachable { .. }
                | EnvironmentResolveError::Store(_) => EnvironmentMcpError::transient(
                    "the environment is not ready; try again shortly",
                ),
                _ => EnvironmentMcpError::new("the environment is no longer available"),
            })?;
        let (client, _) = DataClient::connect_initialized(
            &self.gateway.endpoint_for(self.universe_id, &record),
            self.gateway
                .connect_options("lightspeed-environment-mcp")
                .with_request_timeout(REQUEST_TIMEOUT),
        )
        .await
        .map_err(|error| {
            tracing::warn!(environment_id = %environment_id, %error, "environment MCP dial failed");
            EnvironmentMcpError::transient("the environment is not reachable right now")
        })?;
        Ok(Arc::new(client))
    }
}

/// What a tool call produced.
pub(crate) struct EnvironmentToolResult {
    pub result: CallToolResult,
    /// The environment server the tool ran on.
    pub server: String,
    /// The call's process replaced an earlier one, and no earlier call has
    /// told the model: the state that process held is gone.
    pub restarted: bool,
    /// The variables that the call's process was started without, unless an
    /// earlier call on this worker has told the model.
    pub missing_variables: Vec<MissingVariable>,
}

type ToolListKey = (String, String, String);

/// What the processes that this worker started went without, until a call
/// takes it to the model. Another worker's calls find it in the log only.
#[derive(Clone, Default)]
struct IncompleteStarts(Arc<StdMutex<HashMap<ServerInstanceId, IncompleteStart>>>);

struct IncompleteStart {
    started_at: Instant,
    missing: Vec<MissingVariable>,
}

impl IncompleteStarts {
    /// How long a start waits for a call that never comes.
    const KEPT: Duration = Duration::from_secs(60 * 60);

    fn record(&self, instance: ServerInstanceId, missing: Vec<MissingVariable>) {
        if missing.is_empty() {
            return;
        }
        let mut starts = self.lock();
        starts.retain(|_, start| start.started_at.elapsed() < Self::KEPT);
        starts.insert(
            instance,
            IncompleteStart {
                started_at: Instant::now(),
                missing,
            },
        );
    }

    fn of(&self, instance: &ServerInstanceId) -> Vec<MissingVariable> {
        self.lock()
            .get(instance)
            .map(|start| start.missing.clone())
            .unwrap_or_default()
    }

    fn take(&self, instance: &ServerInstanceId) -> Vec<MissingVariable> {
        self.lock()
            .remove(instance)
            .map(|start| start.missing)
            .unwrap_or_default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<ServerInstanceId, IncompleteStart>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

struct CachedTools {
    fetched_at: Instant,
    tools: Vec<RuntimeMcpTool>,
}

/// MCP over the servers of sessions' environments.
pub(crate) struct EnvironmentMcp {
    dialer: Arc<dyn EnvironmentDialer>,
    variables: Option<EnvironmentVariableResolver>,
    folders: Option<FolderGate>,
    incomplete_starts: IncompleteStarts,
    /// Tool lists by environment, daemon instance and server. A restarted
    /// daemon may run other definitions, so it is listed again.
    tool_lists: Mutex<HashMap<ToolListKey, CachedTools>>,
}

/// One session's use of its machine's servers.
struct Session {
    channel: Arc<dyn ServerChannel>,
    variables: Option<EnvironmentVariableResolver>,
    folders: Option<FolderGate>,
    incomplete_starts: IncompleteStarts,
    environment_id: environments::EnvironmentId,
    key: ServerKey,
    cwd: Option<EnvironmentPath>,
    /// The advertised MCP servers this session may use.
    servers: Vec<ServerName>,
}

/// Why a request has no reply.
enum NoReply {
    /// The server answered with a JSON-RPC error.
    Refused(String),
    /// The request may or may not have run.
    Unknown(&'static str),
    Channel(EnvironmentMcpError),
}

impl EnvironmentMcp {
    pub(crate) fn new(dialer: Arc<dyn EnvironmentDialer>) -> Self {
        Self {
            dialer,
            variables: None,
            folders: None,
            incomplete_starts: IncompleteStarts::default(),
            tool_lists: Mutex::default(),
        }
    }

    pub(crate) fn with_variables(mut self, variables: EnvironmentVariableResolver) -> Self {
        self.variables = Some(variables);
        self
    }

    /// Servers start only once the folders of connected workspaces are in place.
    pub(crate) fn with_folders(mut self, folders: FolderGate) -> Self {
        self.folders = Some(folders);
        self
    }

    async fn session(
        &self,
        session: &SessionId,
        environment: &RemoteMcpEnvironment,
    ) -> Result<(Session, harness::EnvironmentId), EnvironmentMcpError> {
        let machine = environment.machine.as_ref().ok_or_else(|| {
            EnvironmentMcpError::new("this session has no machine whose MCP servers it may use")
        })?;
        let id = harness::EnvironmentId::try_new(&machine.environment_id)
            .map_err(|_| EnvironmentMcpError::new("the environment's id is invalid"))?;
        let channel = self.dialer.dial(&id).await?;
        let handshake = channel.handshake();
        let servers = handshake
            .capabilities
            .server
            .iter()
            .flat_map(|capability| &capability.servers)
            .filter(|server| server.driver.as_str() == MCP_DRIVER)
            .map(|server| server.name.clone())
            .collect();
        let cwd = machine
            .directory
            .as_ref()
            .map(|directory| environment_client::paths::resolve(&handshake.default_cwd, directory))
            .transpose()
            .map_err(|error| {
                EnvironmentMcpError::new(format!("the session's directory is not valid: {error}"))
            })?;
        Ok((
            Session {
                variables: self.variables.clone(),
                folders: self.folders.clone(),
                incomplete_starts: self.incomplete_starts.clone(),
                environment_id: environments::EnvironmentId::try_new(id.as_str())
                    .map_err(|_| EnvironmentMcpError::new("the environment's id is invalid"))?,
                key: process_key(session, cwd.as_ref()),
                cwd,
                servers,
                channel,
            },
            id,
        ))
    }

    async fn look_at_folders(
        &self,
        environment: &RemoteMcpEnvironment,
    ) -> Option<Result<CommandFolders, EnvironmentRegistryError>> {
        let machine = environment.machine.as_ref()?;
        let id = environments::EnvironmentId::try_new(&machine.environment_id).ok()?;
        Some(self.folders.as_ref()?.look(&id, None).await)
    }

    /// The tools of the session's environment servers, named
    /// `<server>__<tool>`. A server that cannot be listed is left out and
    /// named in the warning.
    pub(crate) async fn list_tools(
        &self,
        session: &SessionId,
        environment: &RemoteMcpEnvironment,
    ) -> Result<llm_runtime::mcp::McpListing, EnvironmentMcpError> {
        let (bound, environment_id) = self.session(session, environment).await?;
        let (mut tools, failed) = self
            .list_servers(&bound, &environment_id, &bound.servers)
            .await;
        tools.sort_by(|left, right| left.remote_name.cmp(&right.remote_name));
        Ok(llm_runtime::mcp::McpListing {
            tools,
            warning: failed.map(|_| "tools/list failed on an environment MCP server"),
        })
    }

    /// The definition of `tool`, named `<server>__<tool>`. Only the server
    /// it names is listed, so checking one call starts no other server.
    pub(crate) async fn find_tool(
        &self,
        session: &SessionId,
        environment: &RemoteMcpEnvironment,
        tool: &str,
    ) -> Result<Option<RuntimeMcpTool>, EnvironmentMcpError> {
        let (bound, environment_id) = self.session(session, environment).await?;
        let Some((server, _)) = split_tool(tool, &bound.servers) else {
            return Ok(None);
        };
        let (tools, failed) = self
            .list_servers(&bound, &environment_id, std::slice::from_ref(&server))
            .await;
        if let Some(error) = failed {
            return Err(EnvironmentMcpError::transient(format!(
                "the tools of MCP server {server} could not be listed; try again shortly{}",
                missing_suffix(&error.missing)
            )));
        }
        Ok(tools.into_iter().find(|listed| listed.remote_name == tool))
    }

    /// The tools of `servers`, from the cache or the session's processes,
    /// and the last error of a server that could not be listed.
    async fn list_servers(
        &self,
        bound: &Session,
        environment_id: &harness::EnvironmentId,
        servers: &[ServerName],
    ) -> (Vec<RuntimeMcpTool>, Option<EnvironmentMcpError>) {
        let daemon = bound.channel.handshake().daemon_instance_id.to_string();
        let mut tools = Vec::new();
        let mut failed = None;
        for server in servers {
            let key = (
                environment_id.as_str().to_owned(),
                daemon.clone(),
                server.as_str().to_owned(),
            );
            let cached = self
                .tool_lists
                .lock()
                .await
                .get(&key)
                .filter(|cached| cached.fetched_at.elapsed() < TOOL_LIST_TTL)
                .map(|cached| cached.tools.clone());
            let listed = match cached {
                Some(listed) => listed,
                None => match bound.list_server(server).await {
                    Ok(listed) => {
                        self.tool_lists.lock().await.insert(
                            key,
                            CachedTools {
                                fetched_at: Instant::now(),
                                tools: listed.clone(),
                            },
                        );
                        listed
                    }
                    Err(error) => {
                        tracing::warn!(
                            environment_id = %environment_id,
                            server = %server,
                            reason = %error,
                            "environment MCP server could not be listed"
                        );
                        failed = Some(error);
                        continue;
                    }
                },
            };
            tools.extend(listed);
        }
        (tools, failed)
    }

    /// Call `tool`, named `<server>__<tool>`. `call` identifies the tool
    /// call: a repeat of the same call is answered from its first attempt.
    pub(crate) async fn call_tool(
        &self,
        session: &SessionId,
        environment: &RemoteMcpEnvironment,
        tool: &str,
        arguments: serde_json::Map<String, Value>,
        call: &str,
    ) -> Result<EnvironmentToolResult, EnvironmentMcpError> {
        // Asked while the machine is dialed, so an answer that is "all up to date" costs
        // the call no time.
        let (session, looked) = tokio::join!(
            self.session(session, environment),
            self.look_at_folders(environment),
        );
        let (bound, environment_id) = session?;
        let (server, remote_tool) = split_tool(tool, &bound.servers).ok_or_else(|| {
            EnvironmentMcpError::new(format!(
                "the environment offers no MCP tool {tool}; its tools are named \
                 <server>{ENVIRONMENT_MCP_TOOL_SEPARATOR}<tool>"
            ))
        })?;
        let operation = operation_id("call", call);
        let ensuring = Instant::now();
        if let Some(looked) = looked {
            bound.bring_folders_up_to_date(&server, looked).await;
        }
        let instance = bound.ensure(&server, &operation).await?;
        // Whatever the folders and the start took longer than usual is missing here, so
        // that all of it stays inside the deadline of the call.
        let budget = CALL_BUDGET.min((CALL_BUDGET + START_WAIT).saturating_sub(ensuring.elapsed()));
        let reply = bound
            .request(
                &server,
                &instance.instance_id,
                &operation,
                "tools/call",
                json!({"name": remote_tool, "arguments": arguments}),
                budget,
            )
            .await;
        // The first call of a process says what it was started without,
        // whether it succeeds or not.
        let missing_variables = self.incomplete_starts.take(&instance.instance_id);
        let (result, list_changed) = match reply {
            Ok(reply) => reply,
            Err(error) => {
                let error = match error {
                    NoReply::Refused(message) => EnvironmentMcpError::new(format!(
                        "MCP server {server} refused the call: {message}"
                    )),
                    NoReply::Unknown(reason) => EnvironmentMcpError::new(format!(
                        "MCP server {server} did not answer: {reason}. Whether the call took \
                         effect is unknown. Check the current state before repeating it."
                    )),
                    NoReply::Channel(error) => error,
                };
                return Err(error.without(missing_variables));
            }
        };
        if list_changed {
            self.tool_lists
                .lock()
                .await
                .retain(|key, _| !(key.0 == environment_id.as_str() && key.2 == server.as_str()));
        }
        let result: CallToolResult = serde_json::from_value(result).map_err(|_| {
            EnvironmentMcpError::new(format!(
                "MCP server {server} returned a malformed tool result"
            ))
        })?;
        // Exactly one call of a replacement process claims the note, so the
        // model hears once that the earlier state is gone, whichever caller
        // happened to start the process.
        let restarted =
            instance.generation > 1 && bound.claim_restart_note(&server, &instance).await;
        Ok(EnvironmentToolResult {
            result,
            server: server.as_str().to_owned(),
            restarted,
            missing_variables,
        })
    }
}

impl Session {
    /// A call starts with the latest files, like a command. Its server runs already or
    /// starts next, so nothing about the folders stops the call here: a server that has
    /// to be started waits for folders that were never complete.
    async fn bring_folders_up_to_date(
        &self,
        server: &ServerName,
        looked: Result<CommandFolders, EnvironmentRegistryError>,
    ) {
        let unreadable = |error: EnvironmentRegistryError| {
            tracing::warn!(environment_id = %self.environment_id, server = %server, %error, "could not read the connected folders for an environment MCP call");
        };
        let mut looked = match looked {
            Ok(looked) => looked,
            Err(error) => return unreadable(error),
        };
        looked.folders.retain(|folder| folder.synced.is_some());
        if let Some(gate) = &self.folders
            && let Err(error) = gate.ready(&self.environment_id, None, looked).await
        {
            unreadable(error);
        }
    }

    /// The session's process of `server`, started and initialized.
    async fn ensure(
        &self,
        server: &ServerName,
        start_id: &ServerOperationId,
    ) -> Result<KeyedServerInstance, EnvironmentMcpError> {
        let limits = self.server_limits()?;
        let idle_stop_ms = u64::try_from(IDLE_STOP.as_millis())
            .unwrap_or(u64::MAX)
            .min(limits.max_idle_stop_ms);
        // A live generation keeps its launch environment. Ask envd to reuse
        // it without consulting the vault or risking a spawn that nobody
        // gave the variables to.
        let start = |reuse_only| StartServerParams {
            driver: ServerDriverId::new(MCP_DRIVER).expect("the MCP driver is a valid id"),
            name: server.clone(),
            instance: ServerInstanceSelection::Key {
                reuse_only,
                key: self.key.clone(),
                start_id: start_id.clone(),
                idle_stop_ms,
            },
            release: JournalRelease::Timed,
            cwd: self.cwd.clone(),
            env: BTreeMap::new(),
            secret_env: BTreeMap::new(),
            secret_files: None,
        };
        // The same holds for folders that were never complete: only a new process
        // waits for them.
        let mut may_launch = self.variables.is_none() && self.folders.is_none();
        let mut params = start(!may_launch);
        let mut missing = Vec::new();
        let mut deadline = Instant::now() + START_WAIT;
        let instance = loop {
            let started = match self.channel.start(&params).await {
                Ok(started) => started,
                Err(error) => {
                    // Only a reuse miss permits a launch. Unknown servers and
                    // transport errors must not read any secret.
                    let reuse_missed = matches!(
                        error.protocol_error().map(|e| &e.data),
                        Some(ErrorData::NotFound { reason: None })
                    );
                    if may_launch || !reuse_missed {
                        return Err(channel_error(server, "start", &error).without(missing));
                    }
                    may_launch = true;
                    params = start(false);
                    let ((), resolved) = tokio::try_join!(
                        self.wait_for_folders(server),
                        self.resolve_variables(server, &params.env),
                    )?;
                    missing = resolved.add_to_server(&mut params);
                    if !missing.is_empty() {
                        tracing::warn!(
                            environment_id = %self.environment_id,
                            server = %server,
                            "an environment MCP server starts without all variables{}",
                            missing_suffix(&missing)
                        );
                    }
                    deadline = Instant::now() + START_WAIT;
                    continue;
                }
            };
            let keyed = started.keyed.ok_or_else(|| {
                EnvironmentMcpError::new(
                    "the environment answered a keyed start without its instance",
                )
            })?;
            match started.state {
                ServerInstanceState::Running {} => break keyed,
                // Another caller's launch is in progress.
                ServerInstanceState::Starting {} if Instant::now() < deadline => {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
                ServerInstanceState::Failed { error }
                    if self.cwd.is_some()
                        && matches!(
                            error.data,
                            ErrorData::NotFound { .. }
                                | ErrorData::FailedPrecondition {
                                    reason: PreconditionReason::NotDirectory
                                }
                        ) =>
                {
                    return Err(EnvironmentMcpError::new(format!(
                        "MCP server {server} was not started: the session's directory {} does \
                         not exist or is not a directory",
                        self.cwd.as_ref().map_or("", EnvironmentPath::as_str)
                    )));
                }
                ServerInstanceState::Failed { .. } => {
                    return Err(EnvironmentMcpError::new(format!(
                        "MCP server {server} could not be started on the environment"
                    ))
                    .without(missing));
                }
                _ => {
                    return Err(EnvironmentMcpError::transient(format!(
                        "MCP server {server} is not running yet; try again shortly"
                    ))
                    .without(missing));
                }
            }
        };
        self.incomplete_starts
            .record(instance.instance_id.clone(), missing);
        // Pipelined: the server reads the handshake before any request, in
        // the order the daemon wrote them. The bytes hold nothing that
        // differs between callers, because the daemon accepts a repeated
        // operation only with the same bytes.
        //
        // No client capability is advertised, `roots` included. A server
        // that is offered roots may ask for them as it starts and hold its
        // first tool call until it hears back, as Playwright does. That
        // request lands in the journal before any call's own position, where
        // no call reads, so nobody would answer it. The process already runs
        // in the session's working directory, which is what roots would say.
        let instance_id = &instance.instance_id;
        for (operation, message) in [
            (
                "initialize",
                json!({
                    "jsonrpc": "2.0",
                    "id": "initialize",
                    "method": "initialize",
                    "params": {
                        "protocolVersion": MCP_PROTOCOL_VERSION,
                        "capabilities": {},
                        "clientInfo": {"name": "lightspeed", "version": "1"},
                    },
                }),
            ),
            (
                "initialized",
                json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
            ),
        ] {
            let operation = operation_id(operation, instance_id.as_str());
            self.send(server, instance_id, &operation, &message)
                .await
                .map_err(|error| error.without(self.incomplete_starts.of(instance_id)))?;
        }
        Ok(instance)
    }

    async fn wait_for_folders(&self, server: &ServerName) -> Result<(), EnvironmentMcpError> {
        let Some(folders) = &self.folders else {
            return Ok(());
        };
        let not_started = |reason: &dyn std::fmt::Display| {
            format!("MCP server {server} was not started: {reason}")
        };
        match folders.usable(&self.environment_id).await {
            Ok(FolderReadiness::Ready(folders)) => {
                for outdated in &folders.outdated {
                    tracing::warn!(environment_id = %self.environment_id, server = %server, "an environment MCP server starts although {outdated}");
                }
                Ok(())
            }
            Ok(FolderReadiness::NotYet(reason)) => {
                Err(EnvironmentMcpError::transient(not_started(&reason)))
            }
            Ok(FolderReadiness::Never(reason)) => {
                Err(EnvironmentMcpError::new(not_started(&reason)))
            }
            Err(error) => {
                tracing::warn!(environment_id = %self.environment_id, %error, "could not read the connected folders");
                Err(EnvironmentMcpError::transient(not_started(
                    &"its folders could not be read right now",
                )))
            }
        }
    }

    async fn resolve_variables(
        &self,
        server: &ServerName,
        own: &BTreeMap<String, String>,
    ) -> Result<ResolvedVariables, EnvironmentMcpError> {
        let Some(variables) = &self.variables else {
            return Ok(ResolvedVariables::default());
        };
        variables
            .resolve(
                &self.environment_id,
                VariableTarget::from(self.channel.handshake()),
                own,
            )
            .await
            .map_err(|error| {
                EnvironmentMcpError::transient(format!(
                    "MCP server {server} was not started: {error}"
                ))
            })
    }

    fn server_limits(
        &self,
    ) -> Result<&environment_protocol::data::server::ServerLimits, EnvironmentMcpError> {
        self.channel
            .handshake()
            .limits
            .server
            .as_ref()
            .ok_or_else(|| EnvironmentMcpError::new("the environment runs no servers"))
    }

    async fn send(
        &self,
        server: &ServerName,
        instance: &ServerInstanceId,
        operation: &ServerOperationId,
        message: &Value,
    ) -> Result<SendServerResponse, EnvironmentMcpError> {
        let line = serde_json::to_vec(message)
            .map_err(|_| EnvironmentMcpError::new("the MCP message could not be encoded"))?;
        let data = ServerMessage::new(ByteChunk::from(line))
            .map_err(|_| EnvironmentMcpError::new("the MCP message could not be framed"))?;
        self.channel
            .send(&SendServerParams {
                instance_id: instance.clone(),
                operation_id: operation.clone(),
                data,
            })
            .await
            .map_err(|error| channel_error(server, "send", &error))
    }

    /// Send one request and wait for the reply with its id. Returns the
    /// reply's `result` and whether the server announced a changed tool list
    /// meanwhile.
    async fn request(
        &self,
        server: &ServerName,
        instance: &ServerInstanceId,
        operation: &ServerOperationId,
        method: &str,
        params: Value,
        budget: Duration,
    ) -> Result<(Value, bool), NoReply> {
        let id = operation.as_str();
        let message = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        let receipt = self
            .send(server, instance, operation, &message)
            .await
            .map_err(NoReply::Channel)?;
        // A receipt on an earlier process answers from that process's
        // journal. The request never reaches the process that replaced it.
        let journal = receipt.recorded_on.as_ref().unwrap_or(instance);
        let superseded = receipt.recorded_on.is_some();
        let limits = self.server_limits().map_err(NoReply::Channel)?;
        let max_wait_ms = self.channel.handshake().limits.max_wait_ms;
        let deadline = Instant::now() + budget;
        let mut after = receipt.written_after;
        let mut list_changed = false;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let wait_ms = u64::try_from(remaining.min(READ_WAIT).as_millis())
                .unwrap_or(u64::MAX)
                .min(max_wait_ms);
            let page = self
                .channel
                .read(&ReadServerParams {
                    instance_id: journal.clone(),
                    after,
                    ack: None,
                    max_entries: limits.max_read_entries.min(64),
                    // A process that is gone never answers, so do not wait.
                    wait_ms: if superseded { 0 } else { wait_ms },
                    stderr_tail_bytes: 0,
                })
                .await
                .map_err(|error| NoReply::Channel(channel_error(server, "read", &error)))?;
            for entry in &page.entries {
                let line = match entry {
                    ServerJournalEntry::Message { data, .. } => data.as_bytes(),
                    // The reply may have been in the released range.
                    ServerJournalEntry::Gap { .. } => {
                        return Err(NoReply::Unknown("its output is no longer available"));
                    }
                };
                // Launch wrappers sometimes print to stdout. A line that is
                // not a JSON-RPC message is not the server speaking.
                let Ok(Value::Object(frame)) = serde_json::from_slice::<Value>(line) else {
                    tracing::debug!(server = %server, "skipped a non-JSON line from an MCP server");
                    continue;
                };
                match (frame.get("method").and_then(Value::as_str), frame.get("id")) {
                    (Some(method), Some(request_id)) if !superseded => {
                        self.answer(server, instance, method, request_id).await;
                    }
                    (Some("notifications/tools/list_changed"), None) => list_changed = true,
                    (Some(_), _) => {}
                    (None, Some(reply_id)) if reply_id.as_str() == Some(id) => {
                        if let Some(error) = frame.get("error") {
                            let message = error
                                .get("message")
                                .and_then(Value::as_str)
                                .unwrap_or("the server reported an error");
                            return Err(NoReply::Refused(bounded(message)));
                        }
                        let result = frame.get("result").cloned().unwrap_or(Value::Null);
                        return Ok((result, list_changed));
                    }
                    (None, _) => {}
                }
            }
            after = page.next;
            let ended = !matches!(
                page.state,
                ServerInstanceState::Starting {} | ServerInstanceState::Running {}
            );
            if page.next == page.end && (ended || superseded) {
                return Err(NoReply::Unknown(
                    "its process ended, and the state that process held is gone",
                ));
            }
            if Instant::now() >= deadline {
                if receipt.outcome == ServerSendOutcome::Written {
                    let cancel = json!({
                        "jsonrpc": "2.0",
                        "method": "notifications/cancelled",
                        "params": {"requestId": id, "reason": "timed out"},
                    });
                    let _ = self
                        .send(server, instance, &operation_id("cancel", id), &cancel)
                        .await;
                }
                return Err(NoReply::Unknown("it timed out"));
            }
        }
    }

    /// Answer a request the server sent. The operation id makes the answer
    /// single however many callers read the request.
    async fn answer(
        &self,
        server: &ServerName,
        instance: &ServerInstanceId,
        method: &str,
        request_id: &Value,
    ) {
        let reply = match method {
            "roots/list" => {
                let handshake = self.channel.handshake();
                let cwd = self.cwd.as_ref().unwrap_or(&handshake.default_cwd);
                json!({"result": {"roots": [{
                    "uri": format!("file://{}", cwd.as_str()),
                    "name": "workspace",
                }]}})
            }
            "ping" => json!({"result": {}}),
            // Nothing is offered at initialization, so a compliant server
            // asks for none of this. A request that still arrives while a
            // call is reading is answered where the answer is known, and
            // refused otherwise, so the server is not left waiting.
            _ => json!({"error": {"code": -32601, "message": "Method not found"}}),
        };
        let mut message = json!({"jsonrpc": "2.0", "id": request_id});
        message
            .as_object_mut()
            .expect("a JSON object")
            .extend(reply.as_object().expect("a JSON object").clone());
        let operation = operation_id("reply", &format!("{}/{request_id}", instance.as_str()));
        if let Err(error) = self.send(server, instance, &operation, &message).await {
            tracing::debug!(server = %server, method, reason = %error, "could not answer an MCP server request");
        }
    }

    async fn list_server(
        &self,
        server: &ServerName,
    ) -> Result<Vec<RuntimeMcpTool>, EnvironmentMcpError> {
        let limits = mcp::McpToolDiscoveryLimits::default();
        let listing = uuid::Uuid::new_v4().simple().to_string();
        let instance = self.ensure(server, &operation_id("list", &listing)).await?;
        let mut tools = Vec::new();
        let mut cursor: Option<String> = None;
        for page in 0..limits.max_pages {
            let params = match &cursor {
                Some(cursor) => json!({"cursor": cursor}),
                None => json!({}),
            };
            let operation = operation_id("list", &format!("{listing}/{page}"));
            let (result, _) = self
                .request(
                    server,
                    &instance.instance_id,
                    &operation,
                    "tools/list",
                    params,
                    LIST_BUDGET,
                )
                .await
                .map_err(|error| {
                    match error {
                        NoReply::Refused(message) => EnvironmentMcpError::new(message),
                        NoReply::Unknown(reason) => EnvironmentMcpError::new(reason),
                        NoReply::Channel(error) => error,
                    }
                    .without(self.incomplete_starts.of(&instance.instance_id))
                })?;
            let result: ListToolsResult = serde_json::from_value(result)
                .map_err(|_| EnvironmentMcpError::new("malformed tools/list result"))?;
            for tool in result.tools {
                if tools.len() >= limits.max_tools {
                    return Err(EnvironmentMcpError::new(
                        "tools/list exceeded the tool limit",
                    ));
                }
                // A tool this runtime cannot represent is left out, as a
                // catalog server's would fail its listing; one odd tool
                // should not hide a whole installed server.
                let Ok(tool) = project_tool(tool, limits) else {
                    continue;
                };
                tools.push(RuntimeMcpTool {
                    remote_name: format!(
                        "{}{ENVIRONMENT_MCP_TOOL_SEPARATOR}{}",
                        server.as_str(),
                        tool.name
                    ),
                    description: tool.description,
                    input_schema: tool.input_schema,
                    output_schema: tool.output_schema,
                    annotations: tool
                        .annotations
                        .map(crate::worker::mcp::mcp_tool_annotations),
                });
            }
            cursor = result.next_cursor;
            if cursor.is_none() {
                return Ok(tools);
            }
        }
        Err(EnvironmentMcpError::new(
            "tools/list exceeded the page limit",
        ))
    }

    /// Whether this caller is the one that tells the model about a
    /// replacement process. The claim is a `ping`, which every MCP server
    /// answers and none acts on.
    async fn claim_restart_note(
        &self,
        server: &ServerName,
        instance: &KeyedServerInstance,
    ) -> bool {
        let operation = operation_id("restart-note", instance.instance_id.as_str());
        let ping = json!({"jsonrpc": "2.0", "id": "restart-note", "method": "ping"});
        match self
            .send(server, &instance.instance_id, &operation, &ping)
            .await
        {
            Ok(receipt) => !receipt.replayed,
            // Better to say it twice than never.
            Err(_) => true,
        }
    }
}

/// Split `<server>__<tool>` on the advertised server it names. A server
/// name may itself hold the separator, so the longest match wins.
fn split_tool(tool: &str, servers: &[ServerName]) -> Option<(ServerName, String)> {
    servers
        .iter()
        .filter_map(|server| {
            let rest = tool
                .strip_prefix(server.as_str())?
                .strip_prefix(ENVIRONMENT_MCP_TOOL_SEPARATOR)?;
            (!rest.is_empty()).then(|| (server.clone(), rest.to_owned()))
        })
        .max_by_key(|(server, _)| server.as_str().len())
}

/// The key under which a session's calls share one process. A process keeps the directory it
/// was started in, so a session that has moved to another one gets another process.
fn process_key(session: &SessionId, directory: Option<&EnvironmentPath>) -> ServerKey {
    let digested = |subject: &str| {
        ServerKey::new(format!("session-{}", digest(subject))).expect("a digest is a valid key")
    };
    match directory {
        Some(directory) => digested(&format!("{session}\n{}", directory.as_str())),
        // Session ids and keys share an alphabet, but not the first character and the length.
        None => ServerKey::new(session.as_str()).unwrap_or_else(|_| digested(session.as_str())),
    }
}

/// An operation id for `subject` in the protocol's id grammar, whatever
/// characters the subject holds.
fn operation_id(kind: &str, subject: &str) -> ServerOperationId {
    ServerOperationId::new(format!("{kind}.{}", digest(subject)))
        .expect("a kind and a digest form a valid operation id")
}

fn digest(value: &str) -> String {
    Sha256::digest(value.as_bytes())[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// A server's own error text, cut to a length fit for a tool result.
fn bounded(message: &str) -> String {
    mcp::truncate_utf8_with_ellipsis(message.to_owned(), 1024)
}

fn channel_error(server: &ServerName, step: &str, error: &ClientError) -> EnvironmentMcpError {
    tracing::warn!(server = %server, step, %error, "environment MCP exchange failed");
    match error.protocol_error() {
        // The daemon answered: the request itself cannot succeed as it is.
        Some(protocol) if !protocol.is_retryable() => EnvironmentMcpError::new(format!(
            "the environment refused to {step} MCP server {server}: {}",
            bounded(&protocol.message)
        )),
        _ => EnvironmentMcpError::transient(format!(
            "the environment did not complete the {step} for MCP server {server}; try again shortly"
        )),
    }
}

#[cfg(test)]
mod tests;
