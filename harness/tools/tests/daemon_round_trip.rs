//! The tools against a real daemon, over its own connection loop: transfers
//! between a blob store and the environment, the builtin file and process tools,
//! and skill discovery.

use std::path::{Path, PathBuf};

use environment_client::{ConnectOptions, DataClient};
use environment_daemon::{DaemonRuntime, config::DaemonConfig, server};
use environment_protocol::{
    handshake::ImplementationInfo,
    ids::ProcessId,
    paths::{EnvironmentPath, PathConvention},
};
use tools::{
    environment::process::{
        ContinueProcessRequest, ProcessError, ProcessExecutor, ProcessHandle, ProcessRequest,
        ProcessStatus,
    },
    environment_protocol::{RemoteEnvironmentConnection, RemoteProcessExecutor},
};

fn wire_path(path: &Path) -> EnvironmentPath {
    let text = path.to_str().expect("UTF-8 test path");
    #[cfg(windows)]
    let text = text.strip_prefix(r"\\?\").unwrap_or(text);
    EnvironmentPath::from_native(
        text,
        if cfg!(windows) {
            PathConvention::Windows
        } else {
            PathConvention::Posix
        },
    )
    .expect("environment path")
}

fn command(posix: &str, windows: &str) -> Vec<String> {
    if cfg!(windows) {
        [
            "powershell.exe",
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            windows,
        ]
        .into_iter()
        .map(str::to_owned)
        .collect()
    } else {
        ["sh", "-c", posix].into_iter().map(str::to_owned).collect()
    }
}

fn daemon_config(root: &Path, state_dir: PathBuf) -> DaemonConfig {
    DaemonConfig {
        listen: None,
        cwd: root.to_path_buf(),
        fs_root: root.to_path_buf(),
        state_dir,
        read_only_fs: false,
        registration: None,
        scrubbed_env: Vec::new(),
    }
}

async fn connect(runtime: &DaemonRuntime) -> DataClient {
    let (client_io, server_io) = tokio::io::duplex(1 << 20);
    tokio::spawn(server::serve_stream(runtime.clone(), server_io));
    let options =
        ConnectOptions::new(ImplementationInfo::new("envd-round-trip-test").expect("name"));
    let (client, _) = DataClient::connect_initialized_over(client_io, options)
        .await
        .expect("initialized");
    client
}

fn executor(client: &DataClient) -> RemoteProcessExecutor {
    RemoteEnvironmentConnection::new(client.clone())
        .process_executor()
        .expect("process capability")
}

/// A daemon over a fresh root, its state dir beside the root, and an
/// initialized client connected to it through the real connection loop.
struct Daemon {
    _temp: tempfile::TempDir,
    root: PathBuf,
    runtime: DaemonRuntime,
    client: DataClient,
}

impl Daemon {
    async fn start() -> Self {
        let temp = tempfile::tempdir().expect("tempdir");
        let base = temp.path().canonicalize().expect("canonical temp");
        #[cfg(windows)]
        let base = PathBuf::from(wire_path(&base).to_native());
        let root = base.join("root");
        std::fs::create_dir_all(&root).expect("root");
        let runtime =
            DaemonRuntime::new(daemon_config(&root, base.join("state"))).expect("runtime");
        let client = connect(&runtime).await;
        Self {
            _temp: temp,
            root,
            runtime,
            client,
        }
    }

    fn executor(&self) -> RemoteProcessExecutor {
        executor(&self.client)
    }

    fn path(&self, relative: &str) -> EnvironmentPath {
        let path = if relative.is_empty() {
            self.root.clone()
        } else {
            self.root.join(relative)
        };
        wire_path(&path)
    }
}

#[tokio::test(flavor = "current_thread")]
async fn daemon_without_server_support_refuses_all_server_methods() {
    use environment_protocol::{
        bytes::ByteChunk,
        data::{
            idle::GetIdleParams,
            server::{
                ReadServerParams, SendServerParams, ServerMessage, StartServerParams,
                StopServerParams,
            },
        },
        error::{Capability, ErrorData},
        ids::{ServerDriverId, ServerInstanceId, ServerName, ServerOperationId},
    };

    let daemon = Daemon::start().await;
    let client = &daemon.client;
    assert!(client.initialize_response().capabilities.server.is_none());
    let instance_id = ServerInstanceId::new("instance-1").unwrap();
    let errors = [
        client
            .start_server(&StartServerParams::named(
                ServerDriverId::new("acp").unwrap(),
                ServerName::new("opencode").unwrap(),
                instance_id.clone(),
                Some(daemon.path("")),
            ))
            .await
            .unwrap_err(),
        client
            .send_server(&SendServerParams {
                instance_id: instance_id.clone(),
                operation_id: ServerOperationId::new("op-1").unwrap(),
                data: ServerMessage::new(ByteChunk::new(b"{}")).unwrap(),
            })
            .await
            .unwrap_err(),
        client
            .read_server(&ReadServerParams {
                instance_id: instance_id.clone(),
                after: 0,
                ack: None,
                max_entries: 1,
                wait_ms: 0,
                stderr_tail_bytes: 0,
            })
            .await
            .unwrap_err(),
        client
            .stop_server(&StopServerParams { instance_id })
            .await
            .unwrap_err(),
    ];
    for error in errors {
        assert_eq!(
            error.protocol_error().expect("typed error").data,
            ErrorData::CapabilityUnavailable {
                capability: Capability::Server
            },
        );
    }
    let idle = client.get_idle(&GetIdleParams {}).await.expect("idle");
    assert_eq!(idle.running_server_count, 0);
}

/// The command tools as a session calls them: a start creates a promise, and later
/// calls name the command by it.
mod commands {
    use super::*;
    use harness::{
        BuiltinToolCallRuntime, BuiltinToolSpec, ContextEntryKind, ModelSelection, PromiseId,
        PromiseSource, ProviderApiKind, RunId, SessionId, ToolBatchId, ToolCallId, ToolId,
        ToolInvocationBatchRequest, ToolInvocationRequest, ToolInvocationResult, ToolName, TurnId,
        storage::{BlobStore, InMemoryBlobStore},
    };
    use serde_json::{Value, json};
    use std::sync::Arc;
    use tools::{
        environment::CommandCall,
        runtime::{InlineToolRuntime, ToolCatalog},
    };

    const PROMISE: u64 = 7;

    struct Session {
        blobs: Arc<InMemoryBlobStore>,
        runtime: InlineToolRuntime,
        api: ProviderApiKind,
        calls: u64,
    }

    struct Answer {
        result: ToolInvocationResult,
        text: String,
        json: Value,
    }

    impl Session {
        fn new(daemon: &Daemon, api: ProviderApiKind) -> Self {
            let blobs = Arc::new(InMemoryBlobStore::new());
            let (_, environment) = RemoteEnvironmentConnection::new(daemon.client.clone())
                .into_contexts(blobs.clone());
            Self {
                runtime: InlineToolRuntime::with_environment(
                    environment.with_environment_id("local"),
                    ToolCatalog::new(),
                ),
                blobs,
                api,
                calls: 0,
            }
        }

        /// Starts a command, or continues the one that `command` stands for.
        async fn call(
            &mut self,
            command: Option<&CommandCall>,
            tool: &str,
            arguments: Value,
        ) -> Answer {
            self.calls += 1;
            let arguments_ref = self
                .blobs
                .put_bytes(serde_json::to_vec(&arguments).unwrap())
                .await
                .unwrap();
            let request = ToolInvocationBatchRequest {
                session_id: SessionId::new("session-a"),
                run_id: RunId::new(1),
                turn_id: TurnId::new(self.calls),
                batch_id: ToolBatchId::new(1),
                promise_id_base: PROMISE,
                environment: None,
                environment_use: None,
                agents_policy: None,
                universe_policy: None,
                code_mode_policy: None,
                workspace_attachments: Vec::new(),
                calls: vec![ToolInvocationRequest {
                    builtin: Some(BuiltinToolCallRuntime {
                        spec: BuiltinToolSpec {
                            settings: json!({}),
                        },
                        model: ModelSelection {
                            api_kind: self.api.clone(),
                            provider_id: "provider".to_owned(),
                            model: "model".to_owned(),
                        },
                    }),
                    call_id: ToolCallId::new("call-1"),
                    tool_id: Some(ToolId::new(match command {
                        None => "env.run_process",
                        Some(_) => harness::CONTINUE_PROCESS_TOOL_ID,
                    })),
                    tool_name: ToolName::new(tool),
                    arguments_ref,
                    workflow_tool: None,
                    promise_control: None,
                    remote_mcp: None,
                    commands: Vec::new(),
                }],
            };
            let mut runtime = self.runtime.clone().with_call_scope(&request);
            if let Some(command) = command {
                runtime = runtime.with_command(command.clone());
            }
            let result = runtime
                .invoke_call(&request.calls[0])
                .await
                .expect("tool call");
            assert_eq!(result.status, harness::ToolCallStatus::Succeeded);
            let entry = &result.model_visible_context_entries[0];
            assert!(matches!(entry.kind, ContextEntryKind::ToolResult { .. }));
            let text = self.blobs.read_text(&entry.content.content_ref).await;
            let output = result.output_ref.clone().expect("output");
            let output = self.blobs.read_bytes(&output).await.unwrap();
            Answer {
                text: text.unwrap(),
                json: serde_json::from_slice(&output).unwrap(),
                result,
            }
        }
    }

    /// The command that a start left running, as its effect hands it to the session.
    fn left_running(started: &Answer, text: &str) -> CommandCall {
        let promise_id = PromiseId::from_number(PROMISE);
        let [effect] = started.result.effects.as_slice() else {
            panic!("one promise: {:?}", started.result.effects);
        };
        let process_id = effect.data["process_id"].clone();
        assert_eq!(
            *effect,
            harness::promise_create_effect(
                &promise_id,
                &PromiseSource::Process {
                    environment_id: harness::EnvironmentId::new("local"),
                    process_id: process_id.clone(),
                    command: text.split_whitespace().collect::<Vec<_>>().join(" "),
                },
                None,
            )
        );
        assert_eq!(started.json["status"], "running");
        assert_eq!(started.json["promise"], promise_id.as_str());
        CommandCall {
            process_id,
            promise_id,
        }
    }

    fn assert_settles(ended: &Answer, command: &CommandCall, summary: &str) {
        assert_eq!(
            ended.result.effects,
            [harness::promise_settle_effect(
                &command.promise_id,
                ended.result.output_ref.clone().unwrap(),
                summary.to_owned(),
            )]
        );
        assert_eq!(ended.json["promise"], Value::Null);
    }

    /// ConPTY redraws lines, so exact texts are only expected of a POSIX terminal.
    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn a_running_command_is_read_typed_into_and_read_to_its_end() {
        let daemon = Daemon::start().await;
        let mut session = Session::new(&daemon, ProviderApiKind::OpenAiResponses);
        let text = "printf 'name? '; read name; echo \"hello $name\"; exit 3";
        let started = session
            .call(
                None,
                "exec_command",
                json!({"cmd": text, "tty": true, "yield_time_ms": 0}),
            )
            .await;
        let command = left_running(&started, text);

        let mut seen = started.json["stdout"].as_str().unwrap().to_owned();
        while !seen.contains("name? ") {
            let read = session
                .call(
                    Some(&command),
                    "write_stdin",
                    json!({"promise": "promise_7", "yield_time_ms": 100}),
                )
                .await;
            assert!(read.result.effects.is_empty(), "it still runs");
            assert!(
                read.text.contains("Process running as promise_7\n"),
                "{}",
                read.text
            );
            seen.push_str(read.json["stdout"].as_str().unwrap());
        }

        let ended = session
            .call(
                Some(&command),
                "write_stdin",
                json!({"promise": "promise_7", "chars": "Ada\n", "yield_time_ms": 20_000}),
            )
            .await;
        assert_eq!(
            ended.json["stdout"], "Ada\r\nhello Ada\r\n",
            "only what is new since the last read"
        );
        assert!(
            ended.text.contains("Process exited with code 3\n"),
            "{}",
            ended.text
        );
        assert_settles(&ended, &command, "finished with exit code 3");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn the_timeout_of_bash_ends_the_wait_and_not_the_command() {
        let daemon = Daemon::start().await;
        let mut session = Session::new(&daemon, ProviderApiKind::AnthropicMessages);
        let text = if cfg!(windows) {
            // Short enough to be shown whole.
            "while (!(Test-Path go)) { Start-Sleep -m 50 }; [Console]::Write('done')"
        } else {
            "while [ ! -e go ]; do sleep 0.05; done; printf done"
        };
        let started = session
            .call(None, "Bash", json!({"command": text, "timeout": 100}))
            .await;
        let command = left_running(&started, text);
        assert!(
            started
                .text
                .starts_with("Command running in background with ID: promise_7."),
            "{}",
            started.text
        );

        let read = session
            .call(
                Some(&command),
                "BashOutput",
                json!({"bash_id": "promise_7", "timeout": 0}),
            )
            .await;
        assert_eq!(read.text, "[still running]");
        std::fs::write(daemon.root.join("go"), b"").expect("release the command");
        let ended = session
            .call(
                Some(&command),
                "BashOutput",
                json!({"bash_id": "promise_7", "timeout": 20_000}),
            )
            .await;
        assert_eq!(ended.text, "done\n[exited with code 0]");
        assert_settles(&ended, &command, "finished with exit code 0");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_background_command_is_stopped_by_its_promise() {
        let daemon = Daemon::start().await;
        let mut session = Session::new(&daemon, ProviderApiKind::AnthropicMessages);
        let text = if cfg!(windows) {
            "Start-Sleep -Seconds 60"
        } else {
            "sleep 60"
        };
        let started = session
            .call(
                None,
                "Bash",
                json!({"command": text, "run_in_background": true}),
            )
            .await;
        let command = left_running(&started, text);
        let ended = session
            .call(
                Some(&command),
                "KillShell",
                json!({"shell_id": "promise_7"}),
            )
            .await;
        assert_eq!(ended.text, "[killed]");
        assert_settles(&ended, &command, "was stopped");
    }
}

/// The actual model adapters edit, build and test in a native Windows cwd.
/// This requires the Rust toolchain and MSVC build environment, like the suite.
#[cfg(windows)]
#[tokio::test(flavor = "current_thread")]
async fn model_tools_edit_build_and_test_on_windows() {
    windows_model_task(&[]).await;
}

#[cfg(windows)]
#[tokio::test(flavor = "current_thread")]
#[ignore = "requires PowerShell 7 on PATH and a standard Git for Windows installation"]
async fn model_tools_with_powershell_seven_and_git_bash() {
    use environment_protocol::data::platform::ShellKind;
    windows_model_task(&[ShellKind::PowerShell, ShellKind::GitBash]).await;
}

#[cfg(windows)]
async fn windows_model_task(required: &[environment_protocol::data::platform::ShellKind]) {
    use environment_protocol::data::platform::{OperatingSystem, ShellKind};
    use harness::storage::InMemoryBlobStore;
    use serde_json::json;
    use std::sync::Arc;
    use tools::builtin::{
        BuiltinTool, BuiltinToolContext, BuiltinToolOperation as Op, BuiltinToolSurface as Surface,
    };
    let daemon = Daemon::start().await;
    let project = daemon.root.join("project space 雪");
    std::fs::create_dir(&project).unwrap();
    let initialized = daemon.client.initialize_response();
    initialized
        .validate_platform()
        .expect("consistent discovery");
    assert_eq!(initialized.platform.os, OperatingSystem::Windows);
    assert!(initialized.capabilities.filesystem.as_ref().unwrap().write);
    for kind in required {
        assert!(
            initialized
                .platform
                .shells
                .iter()
                .any(|shell| shell.kind == *kind),
            "required shell {kind:?} is unavailable: {:?}",
            initialized.platform
        );
    }
    if required.contains(&ShellKind::PowerShell) {
        assert_eq!(
            initialized.platform.default_shell,
            Some(ShellKind::PowerShell)
        );
    }
    assert!(matches!(
        initialized.platform.default_shell,
        Some(ShellKind::PowerShell | ShellKind::WindowsPowerShell)
    ));
    assert!(initialized.platform.shells.iter().any(|shell| shell.kind
        == ShellKind::WindowsPowerShell
        && shell.version.starts_with("5.1.")));
    assert!(
        !initialized
            .platform
            .shells
            .iter()
            .any(|shell| shell.kind == ShellKind::Bash)
    );
    let cwd = wire_path(&project);
    let (_, ctx) = RemoteEnvironmentConnection::new(daemon.client.clone())
        .with_cwd(tools::fs::FsPath::from_environment(cwd.clone()))
        .into_contexts(Arc::new(InMemoryBlobStore::new()));
    let ctx = ctx
        .with_environment_id("native-windows")
        .with_operation_id("native-build-test");
    let invoke = async |op, surface, args| {
        BuiltinTool::environment(op, surface)
            .with_one_shot(true)
            .invoke_json(BuiltinToolContext::Environment(&ctx), args)
            .await
            .unwrap()
    };
    for shell in &initialized.platform.shells {
        let cmd = match shell.kind {
            ShellKind::PowerShell | ShellKind::WindowsPowerShell => {
                "[Console]::Write($PSVersionTable.PSVersion.ToString())"
            }
            ShellKind::GitBash => "printf '%s' \"$BASH_VERSION\"",
            ShellKind::Bash => panic!("Unix Bash advertised by Windows"),
        };
        let output = invoke(
            Op::RunProcess,
            Surface::CodexLike,
            json!({"cmd": cmd, "shell": shell.kind}),
        )
        .await;
        assert!(
            output.model_visible_text.contains(&shell.version),
            "{output:?}"
        );
    }
    invoke(Op::ApplyPatch, Surface::CodexLike, json!({"patch": "*** Begin Patch\n*** Add File: src\\main.rs\n+#[test]\n+fn unicode_output() { println!(\"hello 雪\"); assert_eq!(2 + 2, 4); }\n*** End Patch"})).await;
    let file = format!("{}\\src\\main.rs", cwd.to_native());
    let read_only = tools::fs::FsToolContext::new(
        Arc::new(tools::fs::ReadOnlyFileSystem::from_arc(
            ctx.filesystem.as_ref().unwrap().fs.clone(),
        )),
        ctx.blobs.clone(),
    )
    .with_cwd(tools::fs::FsPath::from_environment(cwd.clone()));
    let read = tools::fs::tools::invoke_read_file(
        &read_only,
        serde_json::from_value(json!({"path": file})).unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(read.resolved_path.as_str(), format!("{cwd}/src/main.rs"));
    let read = invoke(
        Op::ReadFile,
        Surface::ClaudeCodeLike,
        json!({"file_path": file}),
    )
    .await;
    assert!(read.model_visible_text.contains("hello 雪"));
    invoke(
        Op::EditFile,
        Surface::ClaudeCodeLike,
        json!({"file_path": file, "old_string": "hello 雪", "new_string": "verified 雪"}),
    )
    .await;
    let glob = invoke(
        Op::Glob,
        Surface::Canonical,
        json!({"pattern": "**/*.rs", "path": "."}),
    )
    .await;
    assert!(glob.model_visible_text.contains("main.rs"));
    let grep = invoke(
        Op::Grep,
        Surface::Canonical,
        json!({"pattern": "verified", "path": "src"}),
    )
    .await;
    assert!(grep.model_visible_text.contains("verified"));
    let list = invoke(Op::ListDir, Surface::Canonical, json!({})).await;
    assert!(list.model_visible_text.contains("src"));
    invoke(
        Op::WriteFile,
        Surface::Canonical,
        json!({"path": "notes\\unicode.txt", "content": "雪"}),
    )
    .await;
    let built = invoke(Op::RunProcess, Surface::CodexLike, json!({"cmd": "rustc --test src/main.rs -o tests.exe; if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }; & .\\tests.exe --nocapture", "workdir": cwd.to_native(), "timeout_ms": 30000})).await;
    assert!(
        built.model_visible_text.contains("verified 雪"),
        "{}",
        built.model_visible_text
    );
    assert!(
        built.model_visible_text.contains("1 passed"),
        "{}",
        built.model_visible_text
    );
    let failed = invoke(
        Op::RunProcess,
        Surface::ClaudeCodeLike,
        json!({"command": "& $env:ComSpec /d /c 'exit 23'"}),
    )
    .await;
    assert_eq!(failed.output_json["exit_code"], 23, "{failed:?}");
    let unavailable = BuiltinTool::environment(Op::RunProcess, Surface::CodexLike)
        .invoke_json(
            BuiltinToolContext::Environment(&ctx),
            json!({"cmd": "echo wrong", "shell": "bash"}),
        )
        .await
        .unwrap_err();
    assert!(matches!(
        unavailable,
        tools::error::ToolError::UnsupportedCapability { .. }
    ));
    // A command without a shell bypasses shell selection entirely.
    let direct = daemon
        .executor()
        .run_process(ProcessRequest {
            cwd: Some(tools::fs::FsPath::from_environment(cwd)),
            ..ProcessRequest::argv([project.join("tests.exe").to_str().unwrap(), "--nocapture"])
        })
        .await
        .unwrap();
    assert_eq!(direct.exit_code, Some(0), "{direct:?}");
    assert!(direct.stdout.text_lossy().contains("verified 雪"));
    daemon.runtime.shutdown().cancel();
}

/// `write_file` with a reference, and `file_reference`: whole files between a machine and
/// the blob store.
mod contents {
    use super::*;
    use environment_client::ClientError;
    use environment_daemon::dispatch::{RequestContext, handle_request};
    use environment_protocol::jsonrpc::Response;
    use harness::{BlobRef, storage::BlobStore};
    use serde_json::json;
    use std::{
        collections::BTreeMap,
        sync::{Arc, Mutex},
    };
    use tools::{
        builtin::{
            BuiltinTool, BuiltinToolContext, BuiltinToolOperation as Op,
            BuiltinToolSurface as Surface,
        },
        environment::EnvironmentToolContext,
        error::ToolResult,
        runtime::ToolInvocationOutput,
    };

    /// Two full parts and a bit.
    const LARGE: usize = 17 * 1024 * 1024 + 7;

    /// What becomes of an answer, after the daemon has done its work.
    enum Answer {
        Kept,
        Lost,
        Instead(serde_json::Value),
    }

    /// Called with a method and how often it was answered.
    type AfterRequest = Box<dyn Fn(&str, usize) -> Answer + Send + Sync>;

    /// A machine whose requests go straight into the daemon.
    struct Machine {
        root: PathBuf,
        client: DataClient,
        answered: Arc<Mutex<BTreeMap<String, usize>>>,
        _temp: tempfile::TempDir,
    }

    impl Machine {
        fn start(after: AfterRequest) -> Self {
            let temp = tempfile::tempdir().expect("tempdir");
            let base = temp.path().canonicalize().expect("canonical temp");
            let base = PathBuf::from(wire_path(&base).to_native());
            let root = base.join("root");
            std::fs::create_dir_all(&root).expect("root");
            let runtime =
                DaemonRuntime::new(daemon_config(&root, base.join("state"))).expect("runtime");
            let answered: Arc<Mutex<BTreeMap<String, usize>>> = Arc::default();
            let after = Arc::new(after);
            let client = DataClient::in_process(runtime.initialize_response(), {
                let answered = answered.clone();
                move |request| {
                    let (runtime, answered, after) =
                        (runtime.clone(), answered.clone(), after.clone());
                    Box::pin(async move {
                        let context = RequestContext::detached();
                        let params = request.params.clone();
                        let result =
                            handle_request(&runtime, &context, &request.method, params).await;
                        let count = {
                            let mut answered = answered.lock().unwrap();
                            let count = answered.entry(request.method.clone()).or_default();
                            *count += 1;
                            *count
                        };
                        match after(&request.method, count) {
                            Answer::Kept => {}
                            Answer::Lost => {
                                return Err(ClientError::Transport("answer lost".to_owned()));
                            }
                            Answer::Instead(value) => {
                                return Ok(Response::success(request.id.clone(), &value));
                            }
                        }
                        Ok(match result {
                            Ok(reply) => Response::success(request.id.clone(), &reply.value),
                            Err(error) => Response::failure(Some(request.id.clone()), error),
                        })
                    })
                }
            });
            Self {
                root,
                client,
                answered,
                _temp: temp,
            }
        }

        fn context(&self, store: &Store) -> EnvironmentToolContext {
            self.context_over(store.blobs.clone())
        }

        fn context_over(&self, blobs: Arc<dyn BlobStore>) -> EnvironmentToolContext {
            let (_, context) = RemoteEnvironmentConnection::new(self.client.clone())
                .with_cwd(tools::fs::FsPath::from_environment(wire_path(&self.root)))
                .into_contexts(blobs);
            context.with_environment_id("test-env")
        }

        /// How often a method was answered since the last call.
        fn answered(&self) -> BTreeMap<String, usize> {
            std::mem::take(&mut *self.answered.lock().unwrap())
        }
    }

    struct Store {
        blobs: Arc<store_fs::FsBlobStore>,
        _directory: tempfile::TempDir,
    }

    impl Store {
        async fn open() -> Self {
            let directory = tempfile::tempdir().expect("store");
            let blobs = store_fs::FsBlobStore::open(directory.path()).await;
            Self {
                blobs: Arc::new(blobs.expect("store")),
                _directory: directory,
            }
        }
    }

    fn bytes(size: usize) -> Vec<u8> {
        (0..size).map(|index| (index % 251) as u8).collect()
    }

    async fn write(
        context: &EnvironmentToolContext,
        surface: Surface,
        path: &str,
        content: &BlobRef,
    ) -> ToolResult<ToolInvocationOutput> {
        let key = if surface == Surface::ClaudeCodeLike {
            "file_path"
        } else {
            "path"
        };
        BuiltinTool::environment(Op::WriteFile, surface)
            .invoke_json(
                BuiltinToolContext::Environment(context),
                json!({key: path, "content_ref": content}),
            )
            .await
    }

    async fn reference(
        context: &EnvironmentToolContext,
        path: &str,
    ) -> ToolResult<ToolInvocationOutput> {
        BuiltinTool::environment(Op::Reference, Surface::Canonical)
            .invoke_json(
                BuiltinToolContext::Environment(context),
                json!({ "path": path }),
            )
            .await
    }

    #[tokio::test(flavor = "current_thread")]
    async fn files_of_any_size_go_both_ways_and_only_if_they_are_missing() {
        let machine = Machine::start(Box::new(|_, _| Answer::Kept));
        for (index, surface) in [
            Surface::Canonical,
            Surface::CodexLike,
            Surface::ClaudeCodeLike,
        ]
        .into_iter()
        .enumerate()
        {
            for size in [0, 5, LARGE] {
                let store = Store::open().await;
                let context = machine.context(&store);
                let content = store.blobs.put_bytes(bytes(size)).await.expect("blob");
                let path = format!("nested/{index}/{size}.bin");
                machine.answered();

                let written = write(&context, surface, &path, &content).await;
                let written = written.expect("write from a reference");
                assert_eq!(written.output_json["bytes_written"], size);
                assert_eq!(
                    std::fs::read(machine.root.join(&path)).expect("written"),
                    bytes(size)
                );
                let parts = if size == LARGE { 3 } else { 1 };
                assert_eq!(machine.answered()["fs/writeFile"], parts);

                write(&context, surface, &path, &content)
                    .await
                    .expect("write the same again");
                assert!(!machine.answered().contains_key("fs/writeFile"));

                let known = reference(&context, &path).await.expect("a known file");
                assert_eq!(known.output_json["content_ref"], content.to_string());
                assert!(!machine.answered().contains_key("fs/readFile"));

                let other = Store::open().await;
                let stored = reference(&machine.context(&other), &path).await;
                let stored = stored.expect("a file that the store misses");
                assert_eq!(stored.output_json, known.output_json);
                assert_eq!(stored.output_json["byte_len"], size);
                assert_eq!(stored.output_json["source"]["id"], "test-env");
                assert_eq!(stored.attachments.len(), 1);
                let tail = size.min(7);
                let end = other
                    .blobs
                    .read_blob_range(&content, (size - tail) as u64, 7)
                    .await
                    .expect("the end of the content");
                assert_eq!(end, bytes(size)[size - tail..]);
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_write_goes_on_after_a_lost_answer() {
        let machine = Machine::start(Box::new(|method, count| {
            if method == "fs/writeFile" && count == 2 {
                Answer::Lost
            } else {
                Answer::Kept
            }
        }));
        let store = Store::open().await;
        let context = machine.context(&store);
        let content = store.blobs.put_bytes(bytes(LARGE)).await.expect("blob");
        std::fs::write(machine.root.join("file"), b"original").expect("file");

        let lost = write(&context, Surface::Canonical, "file", &content).await;
        assert!(lost.is_err());
        assert_eq!(
            std::fs::read(machine.root.join("file")).expect("file"),
            b"original",
            "nobody sees an incomplete file"
        );
        write(&context, Surface::Canonical, "file", &content)
            .await
            .expect("the next call");
        assert_eq!(
            std::fs::read(machine.root.join("file")).expect("file"),
            bytes(LARGE)
        );
        // The first part again, and after its answer only the last one.
        assert_eq!(machine.answered()["fs/writeFile"], 4);
    }

    /// A daemon that restarted, or had too many incomplete files.
    #[tokio::test(flavor = "current_thread")]
    async fn a_write_begins_again_if_the_machine_forgot_its_beginning() {
        let forgotten = || Answer::Instead(json!({"receivedBytes": 0}));
        let once = Machine::start(Box::new(move |method, count| match (method, count) {
            ("fs/writeFile", 2) => forgotten(),
            _ => Answer::Kept,
        }));
        let store = Store::open().await;
        let content = store.blobs.put_bytes(bytes(LARGE)).await.expect("blob");
        write(&once.context(&store), Surface::Canonical, "file", &content)
            .await
            .expect("a second beginning");
        assert_eq!(
            std::fs::read(once.root.join("file")).expect("file"),
            bytes(LARGE)
        );

        let always = Machine::start(Box::new(move |method, _| match method {
            "fs/writeFile" => forgotten(),
            _ => Answer::Kept,
        }));
        let failed = write(
            &always.context(&store),
            Surface::Canonical,
            "file",
            &content,
        )
        .await;
        assert!(failed.is_err(), "it does not go on forever");
    }

    /// Has the beginning of a content from an attempt that was interrupted.
    struct HalfStored(harness::storage::InMemoryBlobStore);

    #[async_trait::async_trait]
    impl BlobStore for HalfStored {
        async fn put_bytes(
            &self,
            bytes: Vec<u8>,
        ) -> Result<BlobRef, harness::storage::BlobStoreError> {
            self.0.put_bytes(bytes).await
        }

        async fn read_bytes(
            &self,
            blob: &BlobRef,
        ) -> Result<Vec<u8>, harness::storage::BlobStoreError> {
            self.0.read_bytes(blob).await
        }

        async fn has_blob(&self, blob: &BlobRef) -> Result<bool, harness::storage::BlobStoreError> {
            self.0.has_blob(blob).await
        }

        async fn stat_blob(
            &self,
            blob: &BlobRef,
        ) -> Result<harness::storage::BlobInfo, harness::storage::BlobStoreError> {
            self.0.stat_blob(blob).await
        }

        async fn put_stream(
            &self,
            _: &BlobRef,
            size: u64,
            source: &mut dyn harness::storage::BlobSource,
        ) -> Result<BlobRef, harness::storage::BlobStoreError> {
            let mut content = bytes(size as usize / 2);
            assert!(source.skip(content.len() as u64).await?);
            loop {
                let chunk = source.read_chunk(1024 * 1024).await?;
                if chunk.is_empty() {
                    return self.0.put_bytes(content).await;
                }
                content.extend(chunk);
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_store_that_has_the_beginning_gets_only_the_rest() {
        let machine = Machine::start(Box::new(|_, _| Answer::Kept));
        std::fs::write(machine.root.join("file"), bytes(LARGE)).expect("file");
        let store = Arc::new(HalfStored(harness::storage::InMemoryBlobStore::new()));
        reference(&machine.context_over(store.clone()), "file")
            .await
            .expect("the rest");
        let content = BlobRef::from_bytes(&bytes(LARGE));
        assert!(store.has_blob(&content).await.expect("has"));
        assert_eq!(machine.answered()["fs/readFile"], 2);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_file_that_changes_while_it_is_read_is_stored_as_it_is_then() {
        let changed = Arc::new(Mutex::new(None::<PathBuf>));
        let machine = Machine::start(Box::new({
            let changed = changed.clone();
            move |method, count| {
                if method == "fs/readFile"
                    && count == 1
                    && let Some(path) = &*changed.lock().unwrap()
                {
                    std::fs::write(path, b"changed").expect("change");
                }
                Answer::Kept
            }
        }));
        let store = Store::open().await;
        let path = machine.root.join("file");
        std::fs::write(&path, bytes(LARGE)).expect("file");
        *changed.lock().unwrap() = Some(path);
        let stored = reference(&machine.context(&store), "file").await;
        let expected = BlobRef::from_bytes(b"changed");
        assert_eq!(
            stored.expect("the later version").output_json["content_ref"],
            expected.to_string()
        );
        assert_eq!(
            store.blobs.read_bytes(&expected).await.expect("stored"),
            b"changed"
        );
        let before = BlobRef::from_bytes(&bytes(LARGE));
        assert!(!store.blobs.has_blob(&before).await.expect("has"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn directories_and_missing_files_are_refused() {
        let machine = Machine::start(Box::new(|_, _| Answer::Kept));
        let store = Store::open().await;
        let context = machine.context(&store);
        let content = store.blobs.put_bytes(bytes(5)).await.expect("blob");
        std::fs::create_dir(machine.root.join("directory")).expect("directory");
        std::fs::write(machine.root.join("directory/keep"), b"keep").expect("keep");
        assert!(
            write(&context, Surface::Canonical, "directory", &content)
                .await
                .is_err()
        );
        assert_eq!(
            std::fs::read(machine.root.join("directory/keep")).expect("keep"),
            b"keep"
        );
        assert!(reference(&context, "directory").await.is_err());
        assert!(reference(&context, "missing").await.is_err());
    }
}

/// Skill discovery over envd's per-root scans: installer layouts under two
/// roots, per-root fingerprint caching, edits that do not change a skill's
/// metadata, and a malformed skill reported as a warning naming its root.
#[tokio::test(flavor = "current_thread")]
async fn skill_discovery_reads_installer_layouts_per_root() {
    use tools::skills::environment::{apply_cached_fingerprints, environment_skill_catalog};
    let daemon = Daemon::start().await;
    let project_root = daemon.root.join("project/.agents/skills");
    let home_root = daemon.root.join("home/.agents/skills");
    let review = project_root.join("review");
    for directory in [&review, &home_root.join("copy")] {
        std::fs::create_dir_all(directory).expect("skill directory");
    }
    let doc = "---\nname: review\ndescription: >-\n  Review code\n  carefully.\n---\nbody one";
    std::fs::write(review.join("SKILL.md"), doc).expect("review");
    std::fs::write(home_root.join("copy/SKILL.md"), doc).expect("copy");
    let folders = ["project", "home"].map(|folder| wire_path(&daemon.root.join(folder)));
    let mut query = tools::environment::sources::scan_query(&folders, "skills").expect("query");

    let first = daemon.client.scan(&query).await.expect("scan");
    let catalog = environment_skill_catalog("machine-a", &first, None).expect("catalog");
    assert!(catalog.warnings.is_empty(), "{:?}", catalog.warnings);
    assert_eq!(catalog.skills.len(), 2, "independent copies stay separate");
    assert!(
        catalog
            .skills
            .iter()
            .all(|skill| skill.description == "Review code carefully.")
    );
    assert_ne!(catalog.skills[0].skill_id, catalog.skills[1].skill_id);
    let other = environment_skill_catalog("machine-b", &first, None).expect("other catalog");
    assert_ne!(catalog.skills[0].skill_id, other.skills[0].skill_id);
    assert_eq!(catalog.root_fingerprints.len(), 2);

    apply_cached_fingerprints(&mut query, &catalog);
    let unchanged = daemon.client.scan(&query).await.expect("rescan");
    let cached =
        environment_skill_catalog("machine-a", &unchanged, Some(&catalog)).expect("cached");
    assert_eq!(cached, catalog);

    std::fs::write(review.join("SKILL.md"), doc.replace("one", "two")).expect("body edit");
    let edited = daemon.client.scan(&query).await.expect("scan after edit");
    let edited =
        environment_skill_catalog("machine-a", &edited, Some(&catalog)).expect("edited catalog");
    assert_eq!(edited.skills, catalog.skills);

    std::fs::write(
        review.join("SKILL.md"),
        "---\nname: broken\ndescription: [invalid]\n---",
    )
    .expect("broken");
    apply_cached_fingerprints(&mut query, &edited);
    let broken = daemon.client.scan(&query).await.expect("scan broken");
    let broken =
        environment_skill_catalog("machine-a", &broken, Some(&edited)).expect("broken catalog");
    assert_eq!(broken.skills.len(), 1, "the other root's skill remains");
    assert_eq!(broken.warnings.len(), 1);
    assert!(
        broken.warnings[0].starts_with(wire_path(&project_root).as_str()),
        "{:?}",
        broken.warnings
    );
}

/// Returns once the daemon runs this many commands.
async fn until_running(client: &DataClient, count: u32) {
    use environment_protocol::data::idle::GetIdleParams;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        let running = client
            .get_idle(&GetIdleParams {})
            .await
            .expect("idle report")
            .running_process_count;
        if running == count {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "{running} commands run instead of {count}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

#[tokio::test(flavor = "current_thread")]
async fn dropping_a_run_process_call_terminates_only_a_command_that_nobody_can_name() {
    let daemon = Daemon::start().await;
    let executor = daemon.executor();
    let run = |process_id: Option<&str>, yield_ms| ProcessRequest {
        process_id: process_id.map(str::to_owned),
        yield_ms,
        ..ProcessRequest::argv(waits_for_go())
    };
    let drop_once_running = async |request, count| {
        let mut call = Box::pin(executor.run_process(request));
        tokio::select! {
            result = &mut call => panic!("the command waits: {result:?}"),
            () = until_running(&daemon.client, count) => {}
        }
    };

    // A handle reached the caller, so this one is the caller's to stop.
    let yielded = executor
        .run_process(run(None, Some(0)))
        .await
        .expect("yielded");
    assert!(yielded.handle.is_some());

    drop_once_running(run(None, None), 2).await;
    until_running(&daemon.client, 1).await;

    drop_once_running(run(Some("cmd-1"), None), 2).await;
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    until_running(&daemon.client, 2).await;
    std::fs::write(daemon.root.join("go"), b"").expect("release the commands");
    let again = executor
        .run_process(run(Some("cmd-1"), None))
        .await
        .expect("another attempt finds it");
    assert_eq!(again.status, ProcessStatus::Succeeded);
    assert_eq!(again.stdout.text_lossy(), "before\nafter\n");
}

/// An answer can be written to a connection that has already broken, and the daemon
/// can't tell. Whoever repeats the call still gets its output.
#[tokio::test(flavor = "current_thread")]
async fn a_repeated_read_brings_the_output_of_a_lost_answer_again() {
    let daemon = Daemon::start().await;
    let executor = daemon.executor();
    executor
        .run_process(ProcessRequest {
            process_id: Some("cmd-1".to_owned()),
            yield_ms: Some(0),
            ..ProcessRequest::argv(waits_for_go())
        })
        .await
        .expect("start");
    std::fs::write(daemon.root.join("go"), b"").expect("release the command");
    let read = async |call: &str| {
        executor
            .continue_process(ContinueProcessRequest {
                series_id: Some(call.to_owned()),
                ..ContinueProcessRequest::wait(ProcessHandle::new("cmd-1"), None)
            })
            .await
            .expect("read")
    };

    let lost = read("call-1").await;
    assert!(lost.stdout.text_lossy().ends_with("after\n"), "{lost:?}");
    assert_eq!(read("call-1").await, lost);

    let next = read("call-2").await;
    assert_eq!(next.status, ProcessStatus::Succeeded);
    assert!(next.stdout.bytes.is_empty(), "every other call goes on");
}

fn process_id(name: &str) -> ProcessId {
    ProcessId::new(name).expect("process id")
}

/// Prints `before`, waits for the file `go` and prints `after`. Every run leaves a
/// line in the file `runs`.
fn waits_for_go() -> Vec<String> {
    command(
        "echo run >> runs; echo before; while [ ! -e go ]; do sleep 0.05; done; echo after",
        "Add-Content runs run; [Console]::Write('before' + [char]10); while (!(Test-Path go)) { Start-Sleep -Milliseconds 50 }; [Console]::Write('after' + [char]10)",
    )
}

/// The worker loses the connection and tries again: the command runs once, and the
/// second attempt gets its output from the beginning.
#[tokio::test(flavor = "current_thread")]
async fn a_start_repeated_over_another_connection_finds_its_command() {
    let daemon = Daemon::start().await;
    let start = || ProcessRequest {
        process_id: Some("cmd-1".to_owned()),
        ..ProcessRequest::argv(waits_for_go())
    };
    let doomed = connect(&daemon.runtime).await;
    let first_attempt = executor(&doomed);
    let (lost, _) = tokio::join!(first_attempt.run_process(start()), async {
        while !daemon.root.join("runs").exists() {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        doomed.close().await
    });
    assert!(
        matches!(lost, Err(ProcessError::ConnectionLost { .. })),
        "{lost:?}"
    );

    let running = daemon
        .executor()
        .run_process(ProcessRequest {
            yield_ms: Some(500),
            ..start()
        })
        .await
        .expect("the second attempt");
    assert_eq!(running.status, ProcessStatus::Running);
    assert_eq!(running.handle, Some(ProcessHandle::new("cmd-1")));
    assert_eq!(running.stdout.text_lossy(), "before\n");

    std::fs::write(daemon.root.join("go"), b"").expect("release the command");
    let finished = daemon
        .executor()
        .continue_process(ContinueProcessRequest::wait(
            ProcessHandle::new("cmd-1"),
            None,
        ))
        .await
        .expect("read to the end");
    assert_eq!(finished.status, ProcessStatus::Succeeded);
    assert_eq!(finished.stdout.text_lossy(), "after\n");

    let again = daemon
        .executor()
        .run_process(start())
        .await
        .expect("a third attempt");
    assert_eq!(again.status, ProcessStatus::Succeeded);
    assert_eq!(again.stdout.text_lossy(), "before\nafter\n");
    let runs = std::fs::read_to_string(daemon.root.join("runs")).expect("runs");
    assert_eq!(runs.lines().count(), 1, "{runs:?}");
}

/// Whoever watches the commands of a session copies the end of one, and the agent
/// that reads it later still gets its output.
#[tokio::test(flavor = "current_thread")]
async fn finished_output_takes_nothing_away_from_a_later_reader() {
    use environment_protocol::data::process::{ProcessWaitEntry, WaitProcessesParams};
    let daemon = Daemon::start().await;
    let executor = daemon.executor();
    let id = process_id("cmd-1");
    let started = executor
        .run_process(ProcessRequest {
            process_id: Some("cmd-1".to_owned()),
            yield_ms: Some(0),
            ..ProcessRequest::argv(command(
                "while [ ! -e go ]; do sleep 0.05; done; printf '%0100000d' 0; exit 3",
                "while (!(Test-Path go)) { Start-Sleep -Milliseconds 50 }; [Console]::Write('0' * 100000); exit 3",
            ))
        })
        .await
        .expect("start");
    assert_eq!(started.status, ProcessStatus::Running);
    assert_eq!(
        executor.finished_output(&id, 1000).await.expect("running"),
        None
    );

    std::fs::write(daemon.root.join("go"), b"").expect("release the command");
    let waited = daemon
        .client
        .wait_processes(&WaitProcessesParams {
            process_ids: vec![id.clone()],
            wait_ms: 20_000,
        })
        .await
        .expect("wait");
    assert!(
        matches!(&waited.processes[..], [ProcessWaitEntry::Exited { .. }]),
        "{waited:?}"
    );

    for (budget, shown, omitted) in [(1000, 1000, 99_000), (200_000, 100_000, 0)] {
        let ended = executor
            .finished_output(&id, budget)
            .await
            .expect("finished output")
            .expect("it ended");
        assert_eq!(ended.status, ProcessStatus::Failed);
        assert_eq!(ended.exit_code, Some(3));
        assert_eq!(ended.stdout.bytes.len(), shown);
        assert_eq!(ended.omitted_bytes, omitted);
    }

    let read = |budget| ContinueProcessRequest {
        max_output_bytes: Some(budget),
        ..ContinueProcessRequest::wait(ProcessHandle::new("cmd-1"), None)
    };
    let later = executor
        .continue_process(read(200_000))
        .await
        .expect("the later reader");
    assert_eq!(later.stdout.bytes, vec![b'0'; 100_000]);
    let rest = executor
        .finished_output(&id, 1000)
        .await
        .expect("finished output")
        .expect("still known");
    assert_eq!(rest.exit_code, Some(3));
    assert!(rest.stdout.bytes.is_empty(), "everything has been read");
}

#[tokio::test(flavor = "current_thread")]
async fn a_missing_working_directory_is_no_lost_result() {
    let daemon = Daemon::start().await;
    let missing = tools::fs::FsPath::from_environment(daemon.path("missing"));
    let error = daemon
        .executor()
        .run_process(ProcessRequest {
            process_id: Some("cmd-1".to_owned()),
            cwd: Some(missing),
            ..ProcessRequest::argv(command("true", "exit 0"))
        })
        .await
        .expect_err("nowhere to run");
    assert!(
        matches!(&error, ProcessError::InvalidRequest { message } if message.contains("missing")),
        "{error}"
    );
}

/// `glob` over a daemon and over an in-memory file system with the same tree selects
/// the same files: the generic fallback follows the grammar and the walk defaults of
/// `fs/globFiles`.
#[tokio::test(flavor = "current_thread")]
async fn generic_glob_selects_what_the_daemon_selects() {
    use environment_protocol::data::fs::{GlobFilesLimits, GlobFilesParams, TreeFilter};
    use harness::storage::InMemoryBlobStore;
    use tools::fs::{
        CreateDirectoryOptions, FileSystem as _, FsPath, FsToolContext, InMemoryFileSystem,
        tools::{GlobArgs, invoke_glob},
    };

    let daemon = Daemon::start().await;
    let memory = InMemoryFileSystem::full_access();
    for (file, contents) in [
        ("a.rs", ""),
        ("notes.md", ""),
        ("sub/b.rs", ""),
        ("sub/deep/c.rs", ""),
        (".hidden/d.rs", ""),
        (".e.rs", ""),
        ("build/out.rs", ""),
        ("skipped.rs", ""),
        ("sub/.gitignore", "deep/\n"),
        (".ignore", "skipped.rs\n"),
    ] {
        let on_disk = daemon.root.join(file);
        std::fs::create_dir_all(on_disk.parent().expect("parent")).expect("directory");
        std::fs::write(on_disk, contents).expect("file");
        let directory = match file.rsplit_once('/') {
            Some((directory, _)) => format!("/tree/{directory}"),
            None => "/tree".to_owned(),
        };
        memory
            .create_directory(
                &FsPath::new(directory).expect("path"),
                CreateDirectoryOptions::recursive(),
            )
            .await
            .expect("directory in memory");
        memory
            .write_file(
                &FsPath::new(format!("/tree/{file}")).expect("path"),
                contents.as_bytes().to_vec(),
            )
            .await
            .expect("file in memory");
    }
    let local = FsToolContext::new(
        std::sync::Arc::new(memory),
        std::sync::Arc::new(InMemoryBlobStore::new()),
    );
    let local_root = FsPath::new("/tree").expect("path");
    let remote_root = daemon.path("");
    let relative = |root: &str, path: &str| path.strip_prefix(root).unwrap_or(path).to_owned();
    for pattern in [
        "*.rs",
        "/*.rs",
        "sub/*.rs",
        "**/*.rs",
        "sub/**",
        "build/",
        "*.{rs,md}",
        "deep/*.rs",
    ] {
        let native = daemon
            .client
            .glob_files(&GlobFilesParams {
                root: remote_root.clone(),
                filter: TreeFilter {
                    include: vec![pattern.into()],
                    ..TreeFilter::default()
                },
                limits: GlobFilesLimits {
                    max_matches: 100,
                    max_files: 1000,
                    max_duration_ms: 10_000,
                },
            })
            .await
            .expect("glob on the daemon");
        let generic = invoke_glob(
            &local,
            GlobArgs {
                pattern: pattern.to_owned(),
                path: Some(local_root.clone().into()),
                max_depth: None,
                limit: None,
            },
        )
        .await
        .expect("generic glob");
        assert_eq!(
            native
                .matches
                .iter()
                .map(|path| relative(remote_root.as_str(), path.as_str()))
                .collect::<Vec<_>>(),
            generic
                .matches
                .iter()
                .map(|path| relative(local_root.as_str(), path.as_str()))
                .collect::<Vec<_>>(),
            "glob {pattern:?}",
        );
    }
}
