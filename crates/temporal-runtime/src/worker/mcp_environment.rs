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
//! - **Start.** A keyed start with the session as key returns the session's
//!   live process or starts its next generation. The daemon stops a process
//!   after [`IDLE_STOP`] without use.
//! - **Initialize.** Every call sends the MCP `initialize` request and the
//!   `initialized` notification under fixed operation ids. The daemon writes
//!   each once per process and answers every other sender with the receipt,
//!   so concurrent first calls need no coordination.
//! - **Call.** The request carries the tool call's identity as its JSON-RPC
//!   id and operation id. Its receipt names the journal position to read
//!   from, and the reply is the journal line with that id.
//!
//! A call that is repeated after its process was replaced is answered from
//! the earlier process's receipt and journal. It is never written to the new
//! process, where it would run a second time.
//!
//! Tools are named `<server>__<tool>`, so the model sees the environment as
//! one MCP server whose tools say which installed server they run on.

use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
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
    error::ErrorData,
    ids::{ServerDriverId, ServerInstanceId, ServerKey, ServerName, ServerOperationId},
    paths::EnvironmentPath,
};
use harness::{ENVIRONMENT_MCP_TOOL_SEPARATOR, RemoteMcpEnvironment, SessionId};
use llm_runtime::RuntimeMcpTool;
use rmcp::model::{CallToolResult, ListToolsResult};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;

use crate::{
    credential_injection::EnvironmentCredentialResolver,
    environments::{gateway::EnvironmentGatewayClientConfig, resolver::EnvironmentResolver},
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
}

impl EnvironmentMcpError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            transient: false,
        }
    }

    fn transient(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            transient: true,
        }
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
            .map_err(|_| EnvironmentMcpError::new("the active environment id is invalid"))?;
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
                    "the active environment is not ready; try again shortly",
                ),
                _ => EnvironmentMcpError::new("the active environment is no longer available"),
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
            EnvironmentMcpError::transient("the active environment is not reachable right now")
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
}

type ToolListKey = (String, String, String);

struct CachedTools {
    fetched_at: Instant,
    tools: Vec<RuntimeMcpTool>,
}

/// MCP over the servers of sessions' environments.
pub(crate) struct EnvironmentMcp {
    dialer: Arc<dyn EnvironmentDialer>,
    credentials: Option<EnvironmentCredentialResolver>,
    /// Tool lists by environment, daemon instance and server. A restarted
    /// daemon may run other definitions, so it is listed again.
    tool_lists: Mutex<HashMap<ToolListKey, CachedTools>>,
}

/// One session's use of the active environment's servers.
struct Session {
    channel: Arc<dyn ServerChannel>,
    credentials: Option<EnvironmentCredentialResolver>,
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
            credentials: None,
            tool_lists: Mutex::default(),
        }
    }

    pub(crate) fn with_credentials(mut self, credentials: EnvironmentCredentialResolver) -> Self {
        self.credentials = Some(credentials);
        self
    }

    async fn session(
        &self,
        session: &SessionId,
        environment: &RemoteMcpEnvironment,
    ) -> Result<(Session, harness::EnvironmentId), EnvironmentMcpError> {
        let active = environment.active.as_ref().ok_or_else(|| {
            EnvironmentMcpError::new(
                "no environment with exec access is active, so its MCP servers are unavailable; \
                 activate one first",
            )
        })?;
        let channel = self.dialer.dial(&active.environment_id).await?;
        let handshake = channel.handshake();
        let servers = handshake
            .capabilities
            .server
            .iter()
            .flat_map(|capability| &capability.servers)
            .filter(|server| server.driver.as_str() == MCP_DRIVER)
            .filter(|server| {
                environment
                    .servers
                    .as_ref()
                    .is_none_or(|allowed| allowed.iter().any(|name| name == server.name.as_str()))
            })
            .map(|server| server.name.clone())
            .collect();
        let cwd = active
            .working_directory
            .as_ref()
            .map(EnvironmentPath::new)
            .transpose()
            .map_err(|_| {
                EnvironmentMcpError::new("the environment's working directory is not a valid path")
            })?;
        Ok((
            Session {
                channel,
                credentials: self.credentials.clone(),
                environment_id: environments::EnvironmentId::try_new(
                    active.environment_id.as_str(),
                )
                .map_err(|_| EnvironmentMcpError::new("the active environment id is invalid"))?,
                key: session_key(session),
                cwd,
                servers,
            },
            active.environment_id.clone(),
        ))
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
            warning: failed.then_some("tools/list failed on an environment MCP server"),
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
        if failed {
            return Err(EnvironmentMcpError::transient(format!(
                "the tools of MCP server {server} could not be listed; try again shortly"
            )));
        }
        Ok(tools.into_iter().find(|listed| listed.remote_name == tool))
    }

    /// The tools of `servers`, from the cache or the session's processes,
    /// and whether a server could not be listed.
    async fn list_servers(
        &self,
        bound: &Session,
        environment_id: &harness::EnvironmentId,
        servers: &[ServerName],
    ) -> (Vec<RuntimeMcpTool>, bool) {
        let daemon = bound.channel.handshake().daemon_instance_id.to_string();
        let mut tools = Vec::new();
        let mut failed = false;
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
                        failed = true;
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
        let (bound, environment_id) = self.session(session, environment).await?;
        let (server, remote_tool) = split_tool(tool, &bound.servers).ok_or_else(|| {
            EnvironmentMcpError::new(format!(
                "the active environment offers no MCP tool {tool}; its tools are named \
                 <server>{ENVIRONMENT_MCP_TOOL_SEPARATOR}<tool>"
            ))
        })?;
        let operation = operation_id("call", call);
        let instance = bound.ensure(&server, &operation).await?;
        let reply = bound
            .request(
                &server,
                &instance.instance_id,
                &operation,
                "tools/call",
                json!({"name": remote_tool, "arguments": arguments}),
                CALL_BUDGET,
            )
            .await;
        let (result, list_changed) = match reply {
            Ok(reply) => reply,
            Err(NoReply::Refused(message)) => {
                return Err(EnvironmentMcpError::new(format!(
                    "MCP server {server} refused the call: {message}"
                )));
            }
            Err(NoReply::Unknown(reason)) => {
                return Err(EnvironmentMcpError::new(format!(
                    "MCP server {server} did not answer: {reason}. Whether the call took effect \
                     is unknown. Check the current state before repeating it."
                )));
            }
            Err(NoReply::Channel(error)) => return Err(error),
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
        })
    }
}

impl Session {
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
        // it without consulting the vault or risking a credential-less spawn.
        let start = |reuse_only, secret_env| StartServerParams {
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
            secret_env,
        };
        let mut resolver = self.credentials.as_ref();
        let mut params = start(resolver.is_some(), BTreeMap::new());
        let mut deadline = Instant::now() + START_WAIT;
        let instance = loop {
            let started = match self.channel.start(&params).await {
                Ok(started) => started,
                Err(error) => {
                    // Only a reuse miss permits a launch. Unknown servers and
                    // transport errors must not trigger credential resolution.
                    let Some(credentials) = resolver.take().filter(|_| {
                        matches!(
                            error.protocol_error().map(|e| &e.data),
                            Some(ErrorData::NotFound { reason: None })
                        )
                    }) else {
                        return Err(channel_error(server, "start", &error));
                    };
                    let secret_env = credentials
                        .resolve_secret_env(&self.environment_id, &BTreeMap::new())
                        .await
                        .map_err(|error| EnvironmentMcpError::new(format!(
                            "could not resolve environment credentials for MCP server {server}: {error}"
                        )))?;
                    params = start(false, secret_env);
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
                ServerInstanceState::Failed { .. } => {
                    return Err(EnvironmentMcpError::new(format!(
                        "MCP server {server} could not be started on the environment"
                    )));
                }
                _ => {
                    return Err(EnvironmentMcpError::transient(format!(
                        "MCP server {server} is not running yet; try again shortly"
                    )));
                }
            }
        };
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
            self.send(server, instance_id, &operation, &message).await?;
        }
        Ok(instance)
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
                .map_err(|error| match error {
                    NoReply::Refused(message) => EnvironmentMcpError::new(message),
                    NoReply::Unknown(reason) => EnvironmentMcpError::new(reason),
                    NoReply::Channel(error) => error,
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

/// The key under which a session's calls share one process. Session ids
/// and keys share an alphabet; a session id the key grammar still refuses,
/// by its first character or its length, is replaced by its digest.
fn session_key(session: &SessionId) -> ServerKey {
    ServerKey::new(session.as_str()).unwrap_or_else(|_| {
        ServerKey::new(format!("session-{}", digest(session.as_str())))
            .expect("a digest is a valid key")
    })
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
