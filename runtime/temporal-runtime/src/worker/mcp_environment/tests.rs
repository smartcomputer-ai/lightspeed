//! The client against a real environment daemon and a real stdio MCP server.
//! The server is a Python script, so these tests need `python3` on `PATH`.

use std::path::PathBuf;

use environment_client::ConnectOptions;
use environment_daemon::{
    DaemonRuntime,
    config::{DaemonConfig, ListenAddr},
};
use environment_protocol::{data::server::StopServerParams, handshake::ImplementationInfo};
use harness::{EnvironmentId, RemoteMcpActiveEnvironment};

use super::*;

const SERVER: &str = include_str!("stdio_server.py");

/// An environment daemon with stdio MCP servers named `counter` and `other`.
struct Environment {
    daemon: DaemonRuntime,
    socket: PathBuf,
    work: PathBuf,
    // Dropped last: the daemon's state and socket live here.
    _directory: tempfile::TempDir,
}

impl Environment {
    fn start() -> Self {
        let server = json!({"command": "python3", "args": ["-u", "-c", SERVER]});
        Self::with_servers(json!({
            "mcpServers": {"counter": server, "other": server},
            // An agent is not an MCP server, whatever it is called.
            "agentServers": {"counter": server},
        }))
    }

    /// `servers` holds the sections of `servers.json`.
    fn with_servers(servers: Value) -> Self {
        // Unix socket addresses have a small platform-specific length limit.
        let directory = tempfile::Builder::new()
            .prefix("ls-mcp-")
            .tempdir_in("/tmp")
            .expect("a temporary directory");
        let base = directory.path().canonicalize().expect("a real path");
        let work = base.join("work");
        let state_dir = base.join("state");
        std::fs::create_dir(&work).expect("work directory");
        std::fs::create_dir(&state_dir).expect("state directory");
        std::fs::write(
            state_dir.join("servers.json"),
            serde_json::to_vec(&servers).expect("launch file"),
        )
        .expect("write the launch file");
        let socket = base.join("envd.sock");
        let daemon = DaemonRuntime::new(DaemonConfig {
            listen: Some(ListenAddr::Unix(socket.clone())),
            cwd: work.clone(),
            fs_root: work.clone(),
            state_dir,
            read_only_fs: false,
            registration: None,
            scrubbed_env: Vec::new(),
        })
        .expect("the daemon starts; is python3 on PATH?");
        tokio::spawn(environment_daemon::server::run(daemon.clone()));
        Self {
            daemon,
            socket,
            work,
            _directory: directory,
        }
    }

    async fn connect(&self) -> DataClient {
        let endpoint = format!("unix://{}", self.socket.display());
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let options = ConnectOptions::new(ImplementationInfo::new("mcp-test").unwrap())
                .with_request_timeout(REQUEST_TIMEOUT);
            match DataClient::connect_initialized(&endpoint, options).await {
                Ok((client, _)) => return client,
                Err(ClientError::Connect { .. }) if Instant::now() < deadline => {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                Err(error) => panic!("connect to the test daemon: {error}"),
            }
        }
    }

    fn mcp(self: &Arc<Self>) -> EnvironmentMcp {
        EnvironmentMcp::new(self.clone())
    }

    /// Stop the session's process of `server`, as its idle window would.
    async fn stop(&self, session: &SessionId, server: &str) {
        let client = self.connect().await;
        let bound = Session {
            channel: Arc::new(client.clone()),
            credentials: None,
            environment_id: environments::EnvironmentId::new("environment-a"),
            key: session_key(session),
            cwd: None,
            servers: Vec::new(),
        };
        let instance = bound
            .ensure(
                &ServerName::new(server).unwrap(),
                &operation_id("stop", &uuid::Uuid::new_v4().to_string()),
            )
            .await
            .expect("the session's process");
        let before = self.daemon.idle_report().await.running_server_count;
        client
            .stop_server(&StopServerParams {
                instance_id: instance.instance_id,
            })
            .await
            .expect("stop");
        let deadline = Instant::now() + Duration::from_secs(15);
        while self.daemon.idle_report().await.running_server_count >= before {
            assert!(Instant::now() < deadline, "the process stops");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

impl Drop for Environment {
    fn drop(&mut self) {
        self.daemon.shutdown().cancel();
    }
}

#[async_trait]
impl EnvironmentDialer for Environment {
    async fn dial(
        &self,
        _environment_id: &EnvironmentId,
    ) -> Result<Arc<dyn ServerChannel>, EnvironmentMcpError> {
        Ok(Arc::new(self.connect().await))
    }
}

fn active(servers: Option<&[&str]>) -> RemoteMcpEnvironment {
    RemoteMcpEnvironment {
        servers: servers.map(|names| names.iter().map(|name| (*name).to_owned()).collect()),
        active: Some(RemoteMcpActiveEnvironment {
            environment_id: EnvironmentId::new("environment-a"),
            working_directory: None,
        }),
    }
}

/// Call a tool and return its text with whether a restart was announced.
async fn call(
    mcp: &EnvironmentMcp,
    session: &str,
    tool: &str,
    call: &str,
) -> Result<(String, bool), EnvironmentMcpError> {
    let called = mcp
        .call_tool(
            &SessionId::new(session),
            &active(None),
            tool,
            serde_json::Map::new(),
            call,
        )
        .await?;
    let result = serde_json::to_value(&called.result).expect("a tool result");
    let text = result["content"][0]["text"]
        .as_str()
        .expect("a text result")
        .to_owned();
    Ok((text, called.restarted))
}

#[tokio::test(flavor = "current_thread")]
async fn stdio_mcp_receives_credentials_from_the_active_environment() {
    use crate::credential_injection::tests::{
        missing_model_api_key_resolver, model_api_key_resolver,
    };

    let script = format!(
        "import os\nassert os.environ.get('OPENAI_API_KEY') == 'environment-token'\n{SERVER}"
    );
    let environment = Arc::new(Environment::with_servers(json!({
        "mcpServers": {"counter": {"command": "python3", "args": ["-u", "-c", script]}},
    })));
    let active = active(None);
    let id = environments::EnvironmentId::try_new(
        active.active.as_ref().unwrap().environment_id.as_str(),
    )
    .unwrap();
    let mcp = environment
        .mcp()
        .with_credentials(model_api_key_resolver(&id).await);

    let listing = mcp
        .list_tools(&SessionId::new("session-a"), &active)
        .await
        .unwrap();
    assert_eq!(listing.warning, None);
    assert!(
        listing
            .tools
            .iter()
            .any(|tool| tool.remote_name == "counter__count")
    );
    assert_eq!(
        call(&mcp, "session-a", "counter__count", "first")
            .await
            .unwrap(),
        ("1".into(), false)
    );

    // Another worker with no usable key can reuse the live generation, but
    // must not launch a replacement without resolving credentials again.
    let unavailable = environment
        .mcp()
        .with_credentials(missing_model_api_key_resolver(&id).await);
    assert_eq!(
        call(&unavailable, "session-a", "counter__count", "second")
            .await
            .unwrap(),
        ("2".into(), false)
    );
    environment
        .stop(&SessionId::new("session-a"), "counter")
        .await;
    let error = call(&unavailable, "session-a", "counter__count", "third")
        .await
        .unwrap_err();
    assert!(
        error
            .message
            .contains("could not resolve environment credentials")
    );
    assert_eq!(
        environment.daemon.idle_report().await.running_server_count,
        0
    );
    assert_eq!(
        call(&mcp, "session-a", "counter__count", "third")
            .await
            .unwrap(),
        ("1".into(), true)
    );
}

#[tokio::test(flavor = "current_thread")]
async fn tools_are_named_after_the_environment_server_they_run_on() {
    let environment = Arc::new(Environment::start());
    let mcp = environment.mcp();
    let session = SessionId::new("session-a");

    let listing = mcp.list_tools(&session, &active(None)).await.unwrap();
    assert_eq!(listing.warning, None);
    let names: Vec<_> = listing
        .tools
        .iter()
        .map(|tool| tool.remote_name.as_str())
        .collect();
    assert_eq!(
        names,
        [
            "counter__count",
            "counter__crash",
            "counter__cwd",
            "counter__echo",
            "counter__key",
            "counter__roots",
            "other__count",
            "other__crash",
            "other__cwd",
            "other__echo",
            "other__key",
            "other__roots",
        ],
        "only MCP servers are listed, each tool under its server"
    );
    assert_eq!(
        listing.tools[0].description.as_deref(),
        Some("Count the calls this process has answered.")
    );
    assert_eq!(listing.tools[0].input_schema["type"], "object");

    let narrowed = mcp
        .list_tools(&session, &active(Some(&["other"])))
        .await
        .unwrap();
    assert!(
        narrowed
            .tools
            .iter()
            .all(|tool| tool.remote_name.starts_with("other__")),
        "the session's subset limits the servers"
    );
    assert_eq!(narrowed.tools.len(), 6);

    // Listing used the session's own processes, one per server.
    assert_eq!(
        environment.daemon.idle_report().await.running_server_count,
        2
    );
}

#[tokio::test(flavor = "current_thread")]
async fn a_session_keeps_one_stateful_process_per_server() {
    let environment = Arc::new(Environment::start());
    let mcp = environment.mcp();

    // The fixture refuses a request that arrives before the handshake and
    // exits when it is initialized twice, so answers prove both happened once.
    assert_eq!(
        call(&mcp, "session-a", "counter__count", "call-1")
            .await
            .unwrap()
            .0,
        "1"
    );
    assert_eq!(
        call(&mcp, "session-a", "counter__count", "call-2")
            .await
            .unwrap()
            .0,
        "2"
    );
    assert_eq!(
        call(&mcp, "session-a", "counter__count", "call-3")
            .await
            .unwrap(),
        ("3".to_owned(), false),
        "the process kept its state, and nothing restarted"
    );

    // Another server and another session each have their own process.
    assert_eq!(
        call(&mcp, "session-a", "other__count", "call-4")
            .await
            .unwrap()
            .0,
        "1"
    );
    assert_eq!(
        call(&mcp, "session-b", "counter__count", "call-5")
            .await
            .unwrap()
            .0,
        "1"
    );
    assert_eq!(
        environment.daemon.idle_report().await.running_server_count,
        3
    );

    // Each process is told which session it serves, so a launch script can
    // keep per-session state such as a browser profile.
    for session in ["session-a", "session-b"] {
        let (key, _) = call(&mcp, session, "counter__key", "call-key")
            .await
            .unwrap();
        assert_eq!(key, session);
    }

    // The process runs in the environment's working directory.
    let (cwd, _) = call(&mcp, "session-a", "counter__cwd", "call-6")
        .await
        .unwrap();
    assert_eq!(PathBuf::from(cwd), environment.work);
}

#[tokio::test(flavor = "current_thread")]
async fn concurrent_first_calls_share_one_initialized_process() {
    let environment = Arc::new(Environment::start());
    let mcp = environment.mcp();
    let (first, second, third) = tokio::join!(
        call(&mcp, "session-a", "counter__count", "call-1"),
        call(&mcp, "session-a", "counter__count", "call-2"),
        call(&mcp, "session-a", "counter__count", "call-3"),
    );
    let mut counts = [first.unwrap().0, second.unwrap().0, third.unwrap().0];
    counts.sort();
    assert_eq!(counts, ["1", "2", "3"], "one process answered every call");
    assert_eq!(
        environment.daemon.idle_report().await.running_server_count,
        1
    );
}

#[tokio::test(flavor = "current_thread")]
async fn a_repeated_call_is_answered_from_its_first_attempt() {
    let environment = Arc::new(Environment::start());
    let mcp = environment.mcp();
    assert_eq!(
        call(&mcp, "session-a", "counter__count", "call-1")
            .await
            .unwrap()
            .0,
        "1"
    );
    assert_eq!(
        call(&mcp, "session-a", "counter__count", "call-1")
            .await
            .unwrap()
            .0,
        "1",
        "the repeat did not run the tool again"
    );
    assert_eq!(
        call(&mcp, "session-a", "counter__count", "call-2")
            .await
            .unwrap()
            .0,
        "2"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn a_replacement_process_is_announced_once_and_never_runs_an_old_call() {
    let environment = Arc::new(Environment::start());
    let mcp = environment.mcp();
    let session = SessionId::new("session-a");
    assert_eq!(
        call(&mcp, "session-a", "counter__count", "call-1")
            .await
            .unwrap()
            .0,
        "1"
    );
    environment.stop(&session, "counter").await;

    // Listing starts the replacement, as building a request with injected
    // tools does. The call that follows still tells the model.
    mcp.tool_lists.lock().await.clear();
    mcp.list_tools(&session, &active(Some(&["counter"])))
        .await
        .unwrap();
    assert_eq!(
        call(&mcp, "session-a", "counter__count", "call-2")
            .await
            .unwrap(),
        ("1".to_owned(), true),
        "a new process starts from nothing, and the model hears so"
    );
    assert_eq!(
        call(&mcp, "session-a", "counter__count", "call-3")
            .await
            .unwrap(),
        ("2".to_owned(), false),
        "the restart is announced once"
    );

    // A repeat of the call the old process answered is answered from the old
    // journal. The new process never sees it.
    assert_eq!(
        call(&mcp, "session-a", "counter__count", "call-1")
            .await
            .unwrap(),
        ("1".to_owned(), false)
    );
    assert_eq!(
        call(&mcp, "session-a", "counter__count", "call-4")
            .await
            .unwrap()
            .0,
        "3"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn a_process_that_dies_mid_call_leaves_the_outcome_unknown() {
    let environment = Arc::new(Environment::start());
    let mcp = environment.mcp();
    assert_eq!(
        call(&mcp, "session-a", "counter__count", "call-1")
            .await
            .unwrap()
            .0,
        "1"
    );
    let error = call(&mcp, "session-a", "counter__crash", "call-2")
        .await
        .expect_err("the server exited without answering");
    assert!(
        error
            .message
            .contains("Whether the call took effect is unknown"),
        "{error}"
    );
    // The repeat is not run on a new process either.
    let repeated = call(&mcp, "session-a", "counter__crash", "call-2")
        .await
        .expect_err("the call stays unanswered");
    assert!(repeated.message.contains("is unknown"), "{repeated}");
    // The next call gets a new process and hears that the state is gone.
    assert_eq!(
        call(&mcp, "session-a", "counter__count", "call-3")
            .await
            .unwrap(),
        ("1".to_owned(), true)
    );
}

#[tokio::test(flavor = "current_thread")]
async fn a_server_request_for_roots_is_answered_with_the_working_directory() {
    let environment = Arc::new(Environment::start());
    let mcp = environment.mcp();
    let (roots, _) = call(&mcp, "session-a", "counter__roots", "call-1")
        .await
        .unwrap();
    let roots: Value = serde_json::from_str(&roots).expect("the roots the server was given");
    assert_eq!(
        roots["roots"][0]["uri"],
        format!("file://{}", environment.work.display())
    );
}

#[tokio::test(flavor = "current_thread")]
async fn calls_name_a_tool_of_an_offered_server_on_an_active_environment() {
    let environment = Arc::new(Environment::start());
    let mcp = environment.mcp();
    let session = SessionId::new("session-a");
    let arguments = serde_json::Map::new;

    for tool in ["count", "missing__count", "counter__", "counter_count"] {
        let error = mcp
            .call_tool(&session, &active(None), tool, arguments(), "call-1")
            .await
            .err()
            .unwrap_or_else(|| panic!("{tool} named no tool"));
        assert!(error.message.contains("offers no MCP tool"), "{error}");
    }
    // A server outside the session's subset is not offered.
    let outside = mcp
        .call_tool(
            &session,
            &active(Some(&["other"])),
            "counter__count",
            arguments(),
            "call-2",
        )
        .await
        .err()
        .expect("the subset excludes the server");
    assert!(outside.message.contains("offers no MCP tool"), "{outside}");
    // The server's own refusal reaches the model as it was given.
    let refused = mcp
        .call_tool(
            &session,
            &active(None),
            "counter__nothing",
            arguments(),
            "call-3",
        )
        .await
        .err()
        .expect("the server knows no such tool");
    assert!(
        refused.message.contains("unknown tool nothing"),
        "{refused}"
    );

    let unbound = RemoteMcpEnvironment {
        servers: None,
        active: None,
    };
    let inactive = mcp
        .call_tool(&session, &unbound, "counter__count", arguments(), "call-4")
        .await
        .err()
        .expect("no environment is active");
    assert!(inactive.message.contains("no environment"), "{inactive}");
    assert!(mcp.list_tools(&session, &unbound).await.is_err());
    assert_eq!(
        environment.daemon.idle_report().await.running_server_count,
        1,
        "refused calls started nothing but the one server that answered"
    );
}

#[test]
fn a_tool_name_splits_on_the_longest_server_it_names() {
    let servers: Vec<_> = ["db", "db__replica", "browser"]
        .into_iter()
        .map(|name| ServerName::new(name).unwrap())
        .collect();
    let split = |tool: &str| {
        split_tool(tool, &servers).map(|(server, tool)| (server.as_str().to_owned(), tool))
    };
    assert_eq!(
        split("browser__open"),
        Some(("browser".into(), "open".into()))
    );
    assert_eq!(split("db__query"), Some(("db".into(), "query".into())));
    assert_eq!(
        split("db__replica__query"),
        Some(("db__replica".into(), "query".into())),
        "a server name may hold the separator"
    );
    assert_eq!(
        split("browser__a__b"),
        Some(("browser".into(), "a__b".into())),
        "and so may a tool name"
    );
    assert_eq!(split("browser"), None);
    assert_eq!(split("browser__"), None);
    assert_eq!(split("other__open"), None);
}

#[test]
fn derived_ids_fit_the_protocol_grammar_whatever_their_subject() {
    for subject in ["", "plain", "with spaces/and:colons", &"long".repeat(200)] {
        let operation = operation_id("call", subject);
        assert!(operation.as_str().len() <= 128);
        assert_eq!(operation, operation_id("call", subject), "{subject}");
        assert_ne!(operation, operation_id("list", subject));
    }
    assert_eq!(
        session_key(&SessionId::new("session-a")).as_str(),
        "session-a",
        "a session id that is a valid key is used as it is"
    );
}

/// The runtime MCP executor with no catalog servers, reaching `environment`.
fn executor(environment: &Arc<Environment>) -> crate::worker::mcp::RuntimeMcpExecutor {
    use crate::worker::mcp::{
        McpPrivateNetworkPolicy, RuntimeMcpExecutor, RuntimeMcpInventoryResolver,
    };
    let servers: Arc<dyn mcp::McpRegistryStore> = Arc::new(mcp::InMemoryMcpRegistryStore::new());
    let secrets: Arc<dyn llm_runtime::secrets::SecretResolver> =
        Arc::new(llm_runtime::secrets::AbsentSecretResolver);
    let policy = McpPrivateNetworkPolicy::default();
    let environment_servers = Arc::new(environment.mcp());
    let inventory = Arc::new(
        RuntimeMcpInventoryResolver::new(servers.clone(), secrets.clone(), policy.clone())
            .with_environment_servers(environment_servers.clone()),
    );
    RuntimeMcpExecutor::new(servers, secrets, inventory, policy)
        .with_environment_servers(environment_servers)
}

fn target(approval: harness::RemoteMcpApprovalPolicy) -> harness::RemoteMcpCallTarget {
    harness::RemoteMcpCallTarget {
        server_id: harness::ENVIRONMENT_MCP_SERVER_ID.to_owned(),
        record_revision: 1,
        server_label: harness::ENVIRONMENT_MCP_SERVER_ID.to_owned(),
        allowed_tools: None,
        approval,
        environment: Some(active(None)),
    }
}

fn tool_call(
    call: &str,
    tool_id: &str,
    remote_mcp: harness::RemoteMcpCallRuntime,
) -> harness::ToolInvocationCallRequest {
    harness::ToolInvocationCallRequest {
        session_id: SessionId::new("session-a"),
        run_id: harness::RunId::new(1),
        turn_id: harness::TurnId::new(1),
        batch_id: harness::ToolBatchId::new(1),
        workspace_attachments: Vec::new(),
        vfs_working_directory: None,
        active_environment_id: Some(EnvironmentId::new("environment-a")),
        environment_policy: None,
        subagents_policy: None,
        code_mode_policy: None,
        promise_id_base: 1,
        call: harness::ToolInvocationRequest {
            call_id: harness::ToolCallId::new(call),
            tool_id: Some(harness::ToolId::new(tool_id)),
            tool_name: harness::ToolName::new("tool"),
            arguments_ref: harness::BlobRef::from_bytes(b"{}"),
            builtin: None,
            workflow_tool: None,
            promise_control: None,
            remote_mcp: Some(remote_mcp),
        },
        sibling_tool_ids: Vec::new(),
        execution: Default::default(),
    }
}

fn search(
    approval_decision: Option<bool>,
    target: harness::RemoteMcpCallTarget,
) -> harness::RemoteMcpCallRuntime {
    harness::RemoteMcpCallRuntime::Search {
        targets: vec![target],
        approval_decision,
    }
}

/// The model-visible text of a completed call.
fn visible(outcome: crate::worker::mcp::RuntimeMcpExecutionOutcome) -> (String, bool) {
    match outcome {
        crate::worker::mcp::RuntimeMcpExecutionOutcome::Completed {
            visible, is_error, ..
        } => (visible, is_error),
        crate::worker::mcp::RuntimeMcpExecutionOutcome::NeedsApproval { .. } => {
            panic!("the call needs no approval")
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn the_model_finds_and_calls_environment_tools_like_any_mcp_server() {
    use harness::RemoteMcpApprovalPolicy::Never;

    let environment = Arc::new(Environment::start());
    let executor = executor(&environment);

    // Search lists the environment as one server whose tools carry the
    // installed server's name.
    let found = executor
        .execute(
            &tool_call(
                "call-1",
                harness::MCP_FIND_TOOLS_TOOL_ID,
                search(None, target(Never)),
            ),
            json!({"query": "count"}),
        )
        .await
        .expect("search");
    let (page, _) = visible(found);
    let page: Value = serde_json::from_str(&page).expect("a page of tools");
    let hits: Vec<_> = page["tools"]
        .as_array()
        .expect("tools")
        .iter()
        .map(|tool| {
            (
                tool["server"].as_str().unwrap(),
                tool["name"].as_str().unwrap(),
            )
        })
        .collect();
    assert!(
        hits.contains(&("environment", "counter__count")),
        "{hits:?}"
    );
    assert!(hits.contains(&("environment", "other__count")), "{hits:?}");

    // The same names call the tool, through search and when injected.
    let called = executor
        .execute(
            &tool_call(
                "call-2",
                harness::MCP_CALL_TOOL_ID,
                search(None, target(Never)),
            ),
            json!({"server": "environment", "tool": "counter__count", "arguments": {}}),
        )
        .await
        .expect("call");
    assert_eq!(visible(called), ("1".to_owned(), false));
    let injected = harness::RemoteMcpCallRuntime::Injected {
        target: target(Never),
        remote_tool_name: "counter__count".to_owned(),
        approval_decision: None,
    };
    let called = executor
        .execute(
            &tool_call("call-3", "mcp_environment", injected.clone()),
            json!({}),
        )
        .await
        .expect("injected call");
    assert_eq!(
        visible(called),
        ("2".to_owned(), false),
        "one process serves both"
    );

    // Arguments are checked against the listed schema before anything runs.
    let invalid = executor
        .execute(
            &tool_call(
                "call-4",
                harness::MCP_CALL_TOOL_ID,
                search(None, target(Never)),
            ),
            json!({"server": "environment", "tool": "counter__echo", "arguments": {"text": 7}}),
        )
        .await
        .err()
        .expect("text must be a string");
    assert!(invalid.contains("do not match its schema"), "{invalid}");

    // After its process was replaced, the next result says so.
    environment
        .stop(&SessionId::new("session-a"), "counter")
        .await;
    let called = executor
        .execute(&tool_call("call-5", "mcp_environment", injected), json!({}))
        .await
        .expect("call after the stop");
    let (text, is_error) = visible(called);
    assert!(!is_error);
    assert!(
        text.starts_with("Note: MCP server counter was started again for this call"),
        "{text}"
    );
    assert!(
        text.ends_with("\n\n1"),
        "the new process starts from nothing: {text}"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn an_approval_gated_environment_tool_runs_only_once_approved() {
    use harness::RemoteMcpApprovalPolicy::Always;

    let environment = Arc::new(Environment::start());
    let executor = executor(&environment);
    let arguments = json!({"server": "environment", "tool": "counter__count", "arguments": {}});
    let request = |decision| {
        tool_call(
            "call-1",
            harness::MCP_CALL_TOOL_ID,
            search(decision, target(Always)),
        )
    };

    let pending = executor
        .execute(&request(None), arguments.clone())
        .await
        .unwrap();
    let crate::worker::mcp::RuntimeMcpExecutionOutcome::NeedsApproval { subject } = pending else {
        panic!("an approval-gated call waits")
    };
    let harness::InteractionSubject::McpToolCall { tool_name, .. } = subject else {
        panic!("the approval names the MCP tool call")
    };
    assert_eq!(tool_name, "counter__count");

    let (rejected, is_error) = visible(
        executor
            .execute(&request(Some(false)), arguments.clone())
            .await
            .unwrap(),
    );
    assert!(is_error && rejected.contains("rejected"), "{rejected}");
    assert_eq!(
        environment.daemon.idle_report().await.running_server_count,
        1,
        "checking the call listed the one server it names, and nothing ran"
    );

    let approved = executor
        .execute(&request(Some(true)), arguments)
        .await
        .unwrap();
    assert_eq!(visible(approved), ("1".to_owned(), false));
}

#[tokio::test(flavor = "current_thread")]
async fn an_unavailable_environment_does_not_fail_a_search() {
    let environment = Arc::new(Environment::start());
    let executor = executor(&environment);
    let mut unbound = target(harness::RemoteMcpApprovalPolicy::Never);
    unbound.environment = Some(RemoteMcpEnvironment {
        servers: None,
        active: None,
    });
    let found = executor
        .execute(
            &tool_call(
                "call-1",
                harness::MCP_FIND_TOOLS_TOOL_ID,
                search(None, unbound),
            ),
            json!({}),
        )
        .await
        .expect("a search with nothing to offer still answers");
    let (text, is_error) = visible(found);
    assert!(!is_error);
    assert!(
        text.contains("no environment with exec access is active"),
        "{text}"
    );
    assert_eq!(
        environment.daemon.idle_report().await.running_server_count,
        0
    );
}

/// Set `LIGHTSPEED_TEST_PLAYWRIGHT_MCP_ARGV` to the command of an installed
/// Playwright MCP server as a JSON array, for example
/// `["/path/to/playwright-mcp", "--headless", "--isolated"]`. The server
/// starts a real browser.
#[tokio::test(flavor = "current_thread")]
#[ignore = "requires an installed Playwright MCP server and a browser"]
async fn an_installed_playwright_server_keeps_a_page_per_session() {
    let argv: Vec<String> = serde_json::from_str(
        &std::env::var("LIGHTSPEED_TEST_PLAYWRIGHT_MCP_ARGV")
            .expect("set LIGHTSPEED_TEST_PLAYWRIGHT_MCP_ARGV to a JSON launch argv"),
    )
    .expect("JSON argv");
    let environment = Arc::new(Environment::with_servers(json!({
        "mcpServers": {"browser": {
            "command": argv[0],
            "args": argv[1..],
            // The server's launcher finds its interpreter through PATH.
            "env": {"PATH": std::env::var("PATH").expect("PATH")},
        }}
    })));
    let mcp = environment.mcp();
    let run = |session: &'static str, tool: &'static str, arguments: Value, call: &'static str| {
        let mcp = &mcp;
        async move {
            let called = mcp
                .call_tool(
                    &SessionId::new(session),
                    &active(None),
                    tool,
                    arguments.as_object().expect("arguments").clone(),
                    call,
                )
                .await
                .unwrap_or_else(|error| panic!("{tool}: {error}"));
            let result = serde_json::to_value(&called.result).expect("a tool result");
            assert_ne!(result["isError"], true, "{tool}: {result}");
            result["content"][0]["text"]
                .as_str()
                .unwrap_or_default()
                .to_owned()
        }
    };

    let listing = mcp
        .list_tools(&SessionId::new("session-a"), &active(None))
        .await
        .expect("tools");
    assert_eq!(listing.warning, None);
    assert!(
        listing
            .tools
            .iter()
            .any(|tool| tool.remote_name == "browser__browser_navigate"),
        "the server's tools are listed under its name"
    );

    let page = "data:text/html,<title>Lightspeed check</title><h1>hello</h1>";
    run(
        "session-a",
        "browser__browser_navigate",
        json!({"url": page}),
        "call-1",
    )
    .await;
    let seen = run(
        "session-a",
        "browser__browser_snapshot",
        json!({}),
        "call-2",
    )
    .await;
    assert!(
        seen.contains("Lightspeed check"),
        "the page is still open: {seen}"
    );

    // Another session has its own browser and has opened nothing.
    let other = run(
        "session-b",
        "browser__browser_snapshot",
        json!({}),
        "call-3",
    )
    .await;
    assert!(!other.contains("Lightspeed check"), "{other}");
    assert_eq!(
        environment.daemon.idle_report().await.running_server_count,
        2
    );
}
