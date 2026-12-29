//! Server conformance through the public client and an isolated envd executable.
#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::{fs, path::Path, process::Stdio, time::Duration};

use environment_client::{ClientError, ConnectOptions, DataClient};
use environment_protocol::{
    bytes::ByteChunk,
    data::{
        idle::GetIdleParams,
        secret::{SecretDelivery, SecretVariable},
        server::{
            JournalRelease, ReadServerParams, ReadServerResponse, SendServerParams,
            SendServerResponse, ServerGapReason, ServerInstanceSelection, ServerInstanceState,
            ServerJournalEntry, ServerMessage, ServerSendOutcome, StartServerParams,
            StartServerResponse, StopServerParams,
        },
    },
    error::{Capability, ErrorData, NotFoundReason, PreconditionReason},
    handshake::ImplementationInfo,
    ids::{ServerInstanceId, ServerKey, ServerName, ServerOperationId},
};
use serde_json::{Value, json};
use tokio::{
    process::{Child, Command},
    time::timeout,
};

const DEADLINE: Duration = Duration::from_secs(15);
const INSTANCE: &str = "test-instance";

struct Daemon {
    child: Child,
    client: DataClient,
    directory: tempfile::TempDir,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        // Let envd clean up a running server when a test assertion unwinds.
        // The child's kill_on_drop remains the fallback for a stuck daemon.
        let Some(pid) = self
            .child
            .id()
            .and_then(|id| rustix::process::Pid::from_raw(id as i32))
        else {
            return;
        };
        let _ = rustix::process::kill_process(pid, rustix::process::Signal::TERM);
        let end = std::time::Instant::now() + Duration::from_secs(3);
        while matches!(self.child.try_wait(), Ok(None)) && std::time::Instant::now() < end {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Daemon {
    /// `servers` holds the sections of `servers.json`.
    async fn new(servers: Value, byte_limits: Option<(u64, u64)>) -> Self {
        // Unix socket addresses have a small platform-specific length limit.
        let directory = tempfile::Builder::new()
            .prefix("ls-server-")
            .tempdir_in("/tmp")
            .unwrap();
        let base = directory.path();
        fs::create_dir(base.join("work")).unwrap();
        fs::create_dir(base.join("state")).unwrap();
        let mut config = servers;
        if let Some((message, backlog)) = byte_limits {
            config["maxMessageBytes"] = json!(message);
            config["maxUnacknowledgedBytes"] = json!(backlog);
        }
        fs::write(
            base.join("state/servers.json"),
            serde_json::to_vec(&config).unwrap(),
        )
        .unwrap();
        let (child, client) = Self::launch(base).await;
        Self {
            child,
            client,
            directory,
        }
    }

    async fn script(script: &str, byte_limits: Option<(u64, u64)>) -> Self {
        Self::new(
            json!({"agentServers": {"peer": {
                "displayName": "Scripted peer", "command": "/bin/sh", "args": ["-c", script]
            }}}),
            byte_limits,
        )
        .await
    }

    /// The same scripted peer in the standard MCP definition shape.
    async fn mcp_script(script: &str) -> Self {
        Self::new(
            json!({"mcpServers": {"peer": {"command": "/bin/sh", "args": ["-c", script]}}}),
            None,
        )
        .await
    }

    async fn launch(base: &Path) -> (Child, DataClient) {
        let endpoint = format!("unix://{}", base.join("envd.sock").display());
        let cwd = base.join("work");
        let mut command = Command::new(env!("CARGO_BIN_EXE_lightspeed-envd"));
        command
            .arg("--listen")
            .arg(&endpoint)
            .arg("--cwd")
            .arg(&cwd)
            .arg("--fs-root")
            .arg(&cwd)
            .arg("--state-dir")
            .arg(base.join("state"))
            .current_dir(&cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .kill_on_drop(true);
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("LIGHTSPEED_ENVD_") {
                command.env_remove(name);
            }
        }
        let mut child = command.spawn().expect("spawn envd");
        let client = timeout(DEADLINE, async {
            loop {
                assert!(
                    child.try_wait().unwrap().is_none(),
                    "envd exited during startup"
                );
                let options = ConnectOptions::new(ImplementationInfo::new("server-test").unwrap())
                    .with_request_timeout(DEADLINE);
                match DataClient::connect_initialized(&endpoint, options).await {
                    Ok((client, _)) => break client,
                    Err(ClientError::Connect { .. }) => {
                        tokio::time::sleep(Duration::from_millis(20)).await
                    }
                    Err(error) => panic!("envd handshake: {error}"),
                }
            }
        })
        .await
        .expect("envd startup deadline");
        (child, client)
    }

    async fn restart_after_kill(&mut self) {
        self.child.kill().await.expect("kill envd abruptly");
        (self.child, self.client) = Self::launch(self.directory.path()).await;
    }

    async fn restart_after_terminate(&mut self) {
        let pid = self
            .child
            .id()
            .and_then(|id| rustix::process::Pid::from_raw(id as i32))
            .expect("running envd");
        rustix::process::kill_process(pid, rustix::process::Signal::TERM).expect("signal envd");
        let status = timeout(DEADLINE, self.child.wait())
            .await
            .expect("graceful shutdown deadline")
            .expect("wait for envd");
        assert!(status.success(), "envd shutdown status {status}");
        (self.child, self.client) = Self::launch(self.directory.path()).await;
    }

    fn start_params(&self) -> StartServerParams {
        let discovery = self.client.initialize_response();
        let servers = &discovery
            .capabilities
            .server
            .as_ref()
            .expect("server capability")
            .servers;
        assert_eq!(servers.len(), 1);
        StartServerParams::named(
            servers[0].driver.clone(),
            servers[0].name.clone(),
            ServerInstanceId::new(INSTANCE).unwrap(),
            Some(discovery.default_cwd.clone()),
        )
    }

    /// A keyed, timed-release start of the one configured server.
    async fn start_keyed(
        &self,
        key: &str,
        start_id: &str,
        idle_stop_ms: u64,
    ) -> StartServerResponse {
        let start = StartServerParams {
            instance: ServerInstanceSelection::Key {
                reuse_only: false,
                key: ServerKey::new(key).unwrap(),
                start_id: ServerOperationId::new(start_id).unwrap(),
                idle_stop_ms,
            },
            release: JournalRelease::Timed,
            ..self.start_params()
        };
        self.client.start_server(&start).await.expect("keyed start")
    }

    /// Send one line to an instance and return its receipt with the reply
    /// line read from the position the receipt names.
    async fn call(
        &self,
        instance: &ServerInstanceId,
        op: &str,
        data: &[u8],
    ) -> (SendServerResponse, Option<Vec<u8>>) {
        let receipt = self
            .client
            .send_server(&SendServerParams {
                instance_id: instance.clone(),
                ..send_params(op, data)
            })
            .await
            .expect("send");
        let journal = receipt.recorded_on.as_ref().unwrap_or(instance);
        let page = self
            .client
            .read_server(&ReadServerParams {
                instance_id: journal.clone(),
                after: receipt.written_after,
                ack: None,
                max_entries: 1,
                stderr_tail_bytes: 0,
                wait_ms: 5_000,
            })
            .await
            .expect("read reply");
        let reply = page.entries.first().map(|entry| message(entry).to_vec());
        (receipt, reply)
    }

    async fn send(&self, op: &str, data: &[u8]) -> Result<ServerSendOutcome, ClientError> {
        self.client
            .send_server(&send_params(op, data))
            .await
            .map(|reply| reply.outcome)
    }

    async fn read(&self, after: u64, ack: Option<u64>, wait_ms: u64) -> ReadServerResponse {
        self.client
            .read_server(&ReadServerParams {
                instance_id: ServerInstanceId::new(INSTANCE).unwrap(),
                after,
                ack,
                max_entries: 16,
                stderr_tail_bytes: 0,
                wait_ms,
            })
            .await
            .expect("read journal")
    }

    async fn stop(&self, mut after: u64) {
        self.client
            .stop_server(&StopServerParams {
                instance_id: ServerInstanceId::new(INSTANCE).unwrap(),
            })
            .await
            .expect("stop tree");
        timeout(DEADLINE, async {
            loop {
                let page = self.read(after, Some(after), 1_000).await;
                match page.state {
                    ServerInstanceState::Stopped {} => return,
                    ServerInstanceState::Running {} | ServerInstanceState::Stopping {} => {
                        after = page.next
                    }
                    other => panic!("unexpected stop state {other:?}"),
                }
            }
        })
        .await
        .expect("stop deadline");
    }
}

fn send_params(op: &str, data: &[u8]) -> SendServerParams {
    SendServerParams {
        instance_id: ServerInstanceId::new(INSTANCE).unwrap(),
        operation_id: ServerOperationId::new(op).unwrap(),
        data: ServerMessage::new(ByteChunk::from(data)).unwrap(),
    }
}

fn message(entry: &ServerJournalEntry) -> &[u8] {
    let ServerJournalEntry::Message { data, .. } = entry else {
        panic!("unexpected journal gap: {entry:?}")
    };
    data.as_bytes()
}

#[tokio::test(flavor = "current_thread")]
async fn server_credentials_are_spawn_only_for_named_and_keyed_instances() {
    // Use a child shell to verify inheritance. Report a match without
    // including the credential itself in stdout or stderr.
    let script = r#"
        while IFS= read -r line; do
            if /bin/sh -c 'test "$LS_TEST_TOKEN" = "fixture-initial-token"'; then
                printf 'matched\n'
            else
                printf 'mismatch\n'
            fi
        done
    "#;
    for keyed in [false, true] {
        let daemon = if keyed {
            Daemon::mcp_script(script).await
        } else {
            Daemon::script(script, None).await
        };
        let mut start = daemon.start_params();
        if keyed {
            start.instance = ServerInstanceSelection::Key {
                reuse_only: false,
                key: ServerKey::new("session").unwrap(),
                start_id: ServerOperationId::new("launch").unwrap(),
                idle_stop_ms: 60_000,
            };
            start.release = JournalRelease::Timed;
        }
        start.secret_env.insert(
            "LS_TEST_TOKEN".into(),
            SecretVariable::value("fixture-initial-token"),
        );
        let started = daemon.client.start_server(&start).await.unwrap();
        assert_eq!(started.state, ServerInstanceState::Running {});
        let id = started.keyed.as_ref().map_or_else(
            || ServerInstanceId::new(INSTANCE).unwrap(),
            |keyed| keyed.instance_id.clone(),
        );

        start.secret_env.insert(
            "LS_TEST_TOKEN".into(),
            SecretVariable::value("fixture-updated-token"),
        );
        assert_eq!(daemon.client.start_server(&start).await.unwrap(), started);
        let (_, reply) = daemon.call(&id, "check-original", b"check").await;
        assert_eq!(reply.as_deref(), Some(b"matched".as_slice()));

        let database =
            rusqlite::Connection::open(daemon.directory.path().join("state/envd.sqlite3")).unwrap();
        let request: String = database
            .query_row(
                "SELECT request FROM server_instances WHERE id = ?1",
                [id.as_str()],
                |row| row.get(0),
            )
            .unwrap();
        let mut expected = start;
        expected.secret_env.clear();
        assert_eq!(
            serde_json::from_str::<StartServerParams>(&request).unwrap(),
            expected
        );
    }
}

#[tokio::test(flavor = "current_thread")]
async fn a_plain_file_setting_can_appear_in_server_output() {
    let daemon = Daemon::script(
        r#"read line; printf '{"id":1,"result":%s}\n' "$(cat "$CONFIG")"; read line"#,
        None,
    )
    .await;
    let mut start = daemon.start_params();
    let mut config = SecretVariable::value("1");
    config.delivery = SecretDelivery::PlainFile;
    start.secret_env.insert("CONFIG".into(), config);
    start.secret_files = Some(vec!["CONFIG".into()]);
    daemon.client.start_server(&start).await.unwrap();
    let id = ServerInstanceId::new(INSTANCE).unwrap();
    let (_, reply) = daemon.call(&id, "report", b"go").await;
    assert_eq!(reply.unwrap(), br#"{"id":1,"result":1}"#);
}

#[tokio::test(flavor = "current_thread")]
async fn server_credentials_are_filtered_before_output_is_persisted() {
    let daemon = Daemon::script(
        r#"
        printf '%s\n' 'ready'
        printf 'diagnostic: %s\n' "$LS_TEST_TOKEN" >&2
        printf '{"token":"%s"}\n' "$LS_TEST_TOKEN"
        "#,
        None,
    )
    .await;
    let mut start = daemon.start_params();
    start.secret_env.insert(
        "LS_TEST_TOKEN".into(),
        SecretVariable::value("fixture-output-token"),
    );
    daemon.client.start_server(&start).await.unwrap();

    let mut cursor = 0;
    let mut entries = Vec::new();
    let tail = timeout(DEADLINE, async {
        loop {
            let page = daemon
                .client
                .read_server(&ReadServerParams {
                    instance_id: ServerInstanceId::new(INSTANCE).unwrap(),
                    after: cursor,
                    ack: None,
                    max_entries: 16,
                    stderr_tail_bytes: 256,
                    wait_ms: 1_000,
                })
                .await
                .unwrap();
            cursor = page.next;
            entries.extend(page.entries);
            match page.state {
                ServerInstanceState::Starting {} | ServerInstanceState::Running {} => {}
                ServerInstanceState::Failed { error } => {
                    assert_eq!(
                        error.kind(),
                        environment_protocol::error::ProtocolErrorKind::ProcessFailed
                    );
                    assert_eq!(error.message, "server stdout contained a launch credential");
                    break page.stderr.expect("requested diagnostics");
                }
                state => panic!("unexpected server state: {state:?}"),
            }
        }
    })
    .await
    .expect("credential in stdout fails the instance");

    assert_eq!(entries.len(), 1);
    assert_eq!(message(&entries[0]), b"ready");
    assert_eq!(tail.data.as_slice(), b"diagnostic: <redacted>\n");
}

#[tokio::test(flavor = "current_thread")]
async fn reserved_variables_and_undeliverable_secrets_are_refused_before_a_launch() {
    let daemon = Daemon::script("read line", None).await;
    let refused = async |change: &dyn Fn(&mut StartServerParams)| {
        let mut start = daemon.start_params();
        change(&mut start);
        let error = daemon.client.start_server(&start).await.unwrap_err();
        let error = error.protocol_error().expect("a protocol error").clone();
        assert!(!error.message.contains("fixture-token"));
        error.data
    };
    let secret = || SecretVariable::value("fixture-token");
    for name in ["LIGHTSPEED_SERVER_KEY", "LIGHTSPEED_ENVD_REGISTRATION_KEY"] {
        for field in ["env", "secretEnv"] {
            let data = refused(&|start| {
                if field == "env" {
                    start.env.insert(name.into(), "fixture-token".into());
                } else {
                    start.secret_env.insert(name.into(), secret());
                }
            })
            .await;
            assert!(
                matches!(&data, ErrorData::InvalidParams { field: Some(found), .. } if found == field),
                "{name}: {data:?}"
            );
        }
    }
    let data = refused(&|start| {
        let mut hidden = secret();
        hidden.delivery = SecretDelivery::Hidden;
        start.secret_env.insert("LS_TEST_TOKEN".into(), hidden);
    })
    .await;
    assert_eq!(
        data,
        ErrorData::CapabilityUnavailable {
            capability: Capability::SecretHidden
        }
    );
    // Nothing was reserved under the instance id.
    let started = daemon
        .client
        .start_server(&daemon.start_params())
        .await
        .unwrap();
    assert_eq!(started.state, ServerInstanceState::Running {});
}

#[tokio::test(flavor = "current_thread")]
async fn a_server_gets_its_definition_the_request_and_renamed_variables() {
    let report = r#"
        read line
        printf '%s|%s|%s|%s|%s\n' "$OWN" "$SHARED" "$REGION" "${ACCOUNT-unset}" "$(cat "$KEY" | wc -c | tr -d ' ')"
        read line
    "#;
    let agent = |source: &str| {
        json!({
            "command": "/bin/sh", "args": ["-c", report],
            "env": {"OWN": "own", "SHARED": "definition"},
            "envFrom": {"ACCOUNT": source, "KEY": "LS_KEY"},
        })
    };
    let daemon = Daemon::new(
        json!({"agentServers": {
            "first": agent("ACCOUNT_A"), "second": agent("ACCOUNT_B"), "third": agent("ACCOUNT_C"),
        }}),
        None,
    )
    .await;
    for (name, account) in [("first", "a"), ("second", "b"), ("third", "unset")] {
        let id = ServerInstanceId::new(name).unwrap();
        let mut start = StartServerParams::named(
            environment_protocol::ids::ServerDriverId::new("acp").unwrap(),
            ServerName::new(name).unwrap(),
            id.clone(),
            None,
        );
        start.env = [
            ("SHARED", "request"),
            ("REGION", "eu"),
            ("ACCOUNT", "of the machine"),
            ("ACCOUNT_A", "a"),
            ("ACCOUNT_B", "b"),
        ]
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .into();
        let mut key = SecretVariable::value("12345");
        key.delivery = SecretDelivery::File;
        start.secret_env.insert("LS_KEY".into(), key);
        start.secret_files = Some(vec!["LS_KEY".into()]);
        let started = daemon.client.start_server(&start).await.unwrap();
        assert_eq!(started.state, ServerInstanceState::Running {});
        let (_, reply) = daemon.call(&id, "report", b"go").await;
        assert_eq!(
            String::from_utf8(reply.expect("reply")).unwrap(),
            format!("own|request|eu|{account}|6")
        );
        // The variables of the environment may change before a retry.
        start.env.clear();
        start.secret_env.clear();
        start.secret_files = Some(Vec::new());
        assert_eq!(daemon.client.start_server(&start).await.unwrap(), started);
    }
}

#[tokio::test(flavor = "current_thread")]
async fn launch_and_send_retries_preserve_identity_and_journal_order() {
    let daemon = Daemon::script(
        "while IFS= read -r line; do printf '%s\\n' \"$line\"; done",
        None,
    )
    .await;
    let start = daemon.start_params();
    let error = daemon
        .client
        .start_server(&StartServerParams {
            name: ServerName::new("unconfigured").unwrap(),
            ..start.clone()
        })
        .await
        .unwrap_err();
    assert_eq!(
        error.protocol_error().unwrap().data,
        ErrorData::NotFound {
            reason: Some(NotFoundReason::UnknownServer)
        }
    );

    daemon.client.start_server(&start).await.expect("start");
    let replay = daemon
        .client
        .start_server(&start)
        .await
        .expect("same reservation");
    assert_eq!(replay.state, ServerInstanceState::Running {});
    let conflict = daemon
        .client
        .start_server(&StartServerParams { cwd: None, ..start })
        .await
        .unwrap_err();
    assert_eq!(
        conflict.protocol_error().unwrap().data,
        ErrorData::FailedPrecondition {
            reason: PreconditionReason::ServerInstanceIdInUse,
        }
    );
    let idle = daemon.client.get_idle(&GetIdleParams {}).await.unwrap();
    assert_eq!((idle.idle_for_ms, idle.running_server_count), (0, 1));
    let (first, sent) =
        tokio::join!(biased; daemon.read(0, None, 5_000), daemon.send("one", b"first"));
    assert_eq!(sent.unwrap(), ServerSendOutcome::Written);
    assert_eq!(first.entries.len(), 1);
    assert_eq!(message(&first.entries[0]), b"first");
    assert_eq!(daemon.read(0, None, 0).await.entries, first.entries);
    assert_eq!(
        daemon.send("one", b"first").await.unwrap(),
        ServerSendOutcome::Written
    );
    let error = daemon.send("one", b"different").await.unwrap_err();
    assert_eq!(
        error.protocol_error().unwrap().data,
        ErrorData::FailedPrecondition {
            reason: PreconditionReason::OperationIdInUse,
        }
    );
    assert_eq!(
        daemon.send("two", b"second").await.unwrap(),
        ServerSendOutcome::Written
    );
    let second = daemon.read(1, Some(1), 5_000).await;
    assert_eq!(second.entries.len(), 1);
    assert_eq!(message(&second.entries[0]), b"second");
    let reread = daemon.read(0, None, 0).await;
    assert_eq!(
        reread.entries[0],
        ServerJournalEntry::Gap {
            from: 1,
            through: 1,
            reason: ServerGapReason::Acknowledged
        }
    );
    assert_eq!(reread.entries[1..], second.entries);
    daemon.stop(2).await;
    assert_eq!(
        daemon.send("one", b"first").await.unwrap(),
        ServerSendOutcome::Written
    );
    assert_eq!(
        daemon
            .client
            .get_idle(&GetIdleParams {})
            .await
            .unwrap()
            .running_server_count,
        0
    );
}

#[tokio::test(flavor = "current_thread")]
async fn full_journal_resumes_after_ack_without_losing_output() {
    // Each line, including its LF, exactly fills the journal. No other line
    // can be published until read acknowledges the preceding position.
    let peer = "printf '0123456789abcdef\\nsecond0123456789\\nthird-0123456789\\n'";
    let daemon = Daemon::script(peer, Some((16, 17))).await;
    daemon
        .client
        .start_server(&daemon.start_params())
        .await
        .unwrap();
    let mut cursor = 0;
    for expected in [
        b"0123456789abcdef",
        b"second0123456789",
        b"third-0123456789",
    ] {
        let page = daemon.read(cursor, Some(cursor), 5_000).await;
        assert_eq!(page.entries.len(), 1);
        assert_eq!(page.next, cursor + 1);
        assert_eq!(page.end, page.next);
        assert_eq!(message(&page.entries[0]), expected);
        cursor = page.next;
    }
    let drained = daemon.read(cursor, Some(cursor), 5_000).await;
    assert!(matches!(drained.state, ServerInstanceState::Exited { .. }));
    assert!(drained.entries.is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn stop_reaps_the_owned_descendant() {
    let daemon = Daemon::script(
        "trap 'wait; exit 0' TERM; sleep 30 & printf '%s\\n' \"$!\"; wait",
        None,
    )
    .await;
    daemon
        .client
        .start_server(&daemon.start_params())
        .await
        .unwrap();
    let page = daemon.read(0, None, 5_000).await;
    let pid = std::str::from_utf8(message(&page.entries[0]))
        .unwrap()
        .parse()
        .unwrap();
    let pid = rustix::process::Pid::from_raw(pid).unwrap();
    assert!(rustix::process::test_kill_process(pid).is_ok());
    daemon.stop(page.next).await;
    assert_eq!(
        rustix::process::test_kill_process(pid),
        Err(rustix::io::Errno::SRCH)
    );
}

#[tokio::test(flavor = "current_thread")]
async fn capture_failure_keeps_prior_stdout_and_separate_stderr() {
    let daemon = Daemon::script("printf 'warning' >&2; printf 'ready\\nunterminated'", None).await;
    daemon
        .client
        .start_server(&daemon.start_params())
        .await
        .unwrap();
    let mut cursor = 0;
    let mut entries = Vec::new();
    timeout(DEADLINE, async {
        loop {
            let page = daemon.read(cursor, None, 1_000).await;
            entries.extend(page.entries);
            cursor = page.next;
            if let ServerInstanceState::Failed { error } = page.state {
                assert_eq!(
                    error.kind(),
                    environment_protocol::error::ProtocolErrorKind::ProcessFailed
                );
                break;
            }
        }
    })
    .await
    .expect("malformed stdout fails the instance");
    assert_eq!(entries.len(), 1);
    assert_eq!(message(&entries[0]), b"ready");
    let page = daemon
        .client
        .read_server(&ReadServerParams {
            instance_id: ServerInstanceId::new(INSTANCE).unwrap(),
            after: cursor,
            ack: Some(cursor),
            max_entries: 1,
            wait_ms: 0,
            stderr_tail_bytes: 4,
        })
        .await
        .unwrap();
    let tail = page.stderr.expect("requested diagnostics");
    assert_eq!(tail.end, 7);
    assert_eq!(tail.data.as_slice(), b"ning");
}

#[tokio::test(flavor = "current_thread")]
async fn a_crash_during_a_partial_write_preserves_the_journal_and_reports_unknown() {
    // A one-byte read and a journaled reply establish that the write started.
    // The peer then leaves the remaining megabyte blocked in the pipe.
    let mut daemon = Daemon::script(
        "dd bs=1 count=1 of=/dev/null 2>/dev/null; printf 'prefix-seen\\n'; exec sleep 30",
        None,
    )
    .await;
    let start = daemon.start_params();
    daemon.client.start_server(&start).await.unwrap();
    let operation = send_params("blocked", &vec![b'x'; 1024 * 1024]);
    let pending_client = daemon.client.clone();
    let pending_operation = operation.clone();
    let send = tokio::spawn(async move { pending_client.send_server(&pending_operation).await });
    let page = daemon.read(0, None, 5_000).await;
    assert_eq!(message(&page.entries[0]), b"prefix-seen");
    assert!(!send.is_finished());
    fs::remove_file(daemon.directory.path().join("state/servers.json")).unwrap();
    daemon.restart_after_kill().await;
    assert!(send.await.unwrap().is_err());
    let catalog = daemon
        .client
        .initialize_response()
        .capabilities
        .server
        .as_ref()
        .expect("old journals remain accessible");
    assert!(catalog.servers.is_empty());
    let restored = daemon.client.start_server(&start).await.unwrap();
    assert_eq!(restored.state, ServerInstanceState::Interrupted {});
    let tail = daemon.read(0, None, 0).await;
    assert_eq!(tail.entries, page.entries);
    assert_eq!(tail.state, restored.state);
    assert_eq!(
        daemon.client.send_server(&operation).await.unwrap().outcome,
        ServerSendOutcome::Unknown
    );
    let fresh = StartServerParams {
        instance: ServerInstanceSelection::Id {
            instance_id: ServerInstanceId::new("fresh-instance").unwrap(),
        },
        ..start
    };
    let error = daemon.client.start_server(&fresh).await.unwrap_err();
    assert_eq!(
        error.protocol_error().unwrap().data,
        ErrorData::NotFound {
            reason: Some(NotFoundReason::UnknownServer)
        }
    );
    assert_eq!(
        daemon
            .client
            .get_idle(&GetIdleParams {})
            .await
            .unwrap()
            .running_server_count,
        0
    );
}

#[tokio::test(flavor = "current_thread")]
async fn daemon_shutdown_stops_servers_through_the_graceful_stop_path() {
    let mut daemon = Daemon::script(
        "trap 'printf \"%s\\n\" terminated; exit 0' TERM; printf 'ready\\n'; sleep 30 & wait",
        None,
    )
    .await;
    let start = daemon.start_params();
    daemon.client.start_server(&start).await.unwrap();
    let page = daemon.read(0, None, 5_000).await;
    assert_eq!(message(&page.entries[0]), b"ready");
    daemon.restart_after_terminate().await;
    let page = daemon.read(0, None, 0).await;
    assert_eq!(page.state, ServerInstanceState::Stopped {});
    let lines: Vec<_> = page.entries.iter().map(message).collect();
    assert_eq!(lines, [b"ready".as_slice(), b"terminated"]);
    assert_eq!(
        daemon.client.start_server(&start).await.unwrap().state,
        ServerInstanceState::Stopped {}
    );
}

/// Counts the lines it has answered, so a reply shows whether the process
/// that answered still holds the state of earlier calls.
const COUNTING_PEER: &str =
    "n=0; while IFS= read -r line; do n=$((n+1)); printf '%s %s\\n' \"$n\" \"$line\"; done";

async fn running_servers(daemon: &Daemon) -> u32 {
    daemon
        .client
        .get_idle(&GetIdleParams {})
        .await
        .unwrap()
        .running_server_count
}

#[tokio::test(flavor = "current_thread")]
async fn callers_of_a_key_share_one_stateful_process_and_learn_who_started_it() {
    let daemon = Daemon::mcp_script(COUNTING_PEER).await;
    assert_eq!(
        daemon
            .client
            .initialize_response()
            .capabilities
            .server
            .as_ref()
            .unwrap()
            .servers[0]
            .driver
            .as_str(),
        "mcp",
        "the section sets the driver"
    );
    let first = daemon.start_keyed("session-1", "call-1", 60_000).await;
    assert_eq!(first.state, ServerInstanceState::Running {});
    let instance = first.keyed.expect("a keyed start reports its instance");
    assert_eq!(instance.generation, 1);
    assert_eq!(instance.started_by.as_str(), "call-1");

    // A second caller reaches the same process and sees who started it.
    let second = daemon.start_keyed("session-1", "call-2", 60_000).await;
    assert_eq!(second.keyed.as_ref(), Some(&instance));
    assert_eq!(running_servers(&daemon).await, 1);

    let (receipt, reply) = daemon.call(&instance.instance_id, "call-1", b"open").await;
    assert_eq!(receipt.outcome, ServerSendOutcome::Written);
    assert_eq!(receipt.written_after, 0);
    assert!(
        !receipt.replayed,
        "the first request of an operation writes it"
    );
    assert_eq!(reply.as_deref(), Some(&b"1 open"[..]));
    let (again, reply) = daemon.call(&instance.instance_id, "call-1", b"open").await;
    assert!(
        again.replayed,
        "a repeat reports the receipt and writes nothing"
    );
    assert_eq!(reply.as_deref(), Some(&b"1 open"[..]));
    let (receipt, reply) = daemon.call(&instance.instance_id, "call-2", b"click").await;
    assert_eq!(
        receipt.written_after, 1,
        "the reply follows the earlier call's"
    );
    assert_eq!(
        reply.as_deref(),
        Some(&b"2 click"[..]),
        "the process kept its state"
    );

    // Another key is another process with its own state.
    let other = daemon.start_keyed("session-2", "call-3", 60_000).await;
    let other = other.keyed.unwrap();
    assert_ne!(other.instance_id, instance.instance_id);
    let (_, reply) = daemon.call(&other.instance_id, "call-3", b"open").await;
    assert_eq!(reply.as_deref(), Some(&b"1 open"[..]));
    assert_eq!(running_servers(&daemon).await, 2);
}

#[tokio::test(flavor = "current_thread")]
async fn an_idle_keyed_process_stops_and_a_repeated_send_never_reaches_its_successor() {
    const IDLE_STOP_MS: u64 = 400;
    let daemon = Daemon::mcp_script(COUNTING_PEER).await;
    let first = daemon
        .start_keyed("session-1", "call-1", IDLE_STOP_MS)
        .await
        .keyed
        .unwrap();
    let (_, reply) = daemon.call(&first.instance_id, "call-1", b"open").await;
    assert_eq!(reply.as_deref(), Some(&b"1 open"[..]));

    // An in-flight read is use: the window does not run under it.
    let waited = daemon
        .client
        .read_server(&ReadServerParams {
            instance_id: first.instance_id.clone(),
            after: 1,
            ack: None,
            max_entries: 1,
            stderr_tail_bytes: 0,
            wait_ms: IDLE_STOP_MS * 3,
        })
        .await
        .unwrap();
    assert_eq!(waited.state, ServerInstanceState::Running {});

    // Nothing reads or sends: envd stops the process on its own.
    timeout(DEADLINE, async {
        while running_servers(&daemon).await != 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the idle window stops the process");

    // The next call gets a fresh process and can tell it started it.
    let second = daemon
        .start_keyed("session-1", "call-2", 60_000)
        .await
        .keyed
        .unwrap();
    assert_ne!(second.instance_id, first.instance_id);
    assert_eq!(second.generation, 2);
    assert_eq!(second.started_by.as_str(), "call-2");

    // A retry of the first call addresses the new process. envd answers
    // from the old receipt, and the old journal still holds the reply.
    let (receipt, reply) = daemon.call(&second.instance_id, "call-1", b"open").await;
    assert_eq!(receipt.recorded_on.as_ref(), Some(&first.instance_id));
    assert!(receipt.replayed);
    assert_eq!(receipt.outcome, ServerSendOutcome::Written);
    assert_eq!(reply.as_deref(), Some(&b"1 open"[..]));

    // The new process never saw that line: its first answer is its own.
    let (receipt, reply) = daemon.call(&second.instance_id, "call-2", b"click").await;
    assert_eq!(receipt.recorded_on, None);
    assert_eq!(reply.as_deref(), Some(&b"1 click"[..]));
}

#[tokio::test(flavor = "current_thread")]
async fn a_keyed_process_finds_its_key_in_its_environment() {
    // Every key runs the same launch definition, so the variable is how a
    // launch script gives each key something of its own, such as a directory.
    let peer = "printf '%s\\n' \"${LIGHTSPEED_SERVER_KEY-unset}\"; exec sleep 30";
    let daemon = Daemon::mcp_script(peer).await;
    for key in ["session-1", "session-2"] {
        let instance = daemon
            .start_keyed(key, "call-1", 60_000)
            .await
            .keyed
            .unwrap();
        let page = daemon
            .client
            .read_server(&ReadServerParams {
                instance_id: instance.instance_id,
                after: 0,
                ack: None,
                max_entries: 1,
                stderr_tail_bytes: 0,
                wait_ms: 5_000,
            })
            .await
            .unwrap();
        assert_eq!(message(&page.entries[0]), key.as_bytes());
    }

    // An instance the caller names has no key.
    daemon
        .client
        .start_server(&daemon.start_params())
        .await
        .unwrap();
    let page = daemon.read(0, None, 5_000).await;
    assert_eq!(message(&page.entries[0]), b"unset");
}
