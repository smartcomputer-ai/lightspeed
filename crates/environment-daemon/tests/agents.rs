//! Agent conformance through the public client and an isolated envd executable.
#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::{fs, path::Path, process::Stdio, time::Duration};

use environment_client::{ClientError, ConnectOptions, DataClient};
use environment_protocol::{
    bytes::ByteChunk,
    data::{
        agent::{
            AgentGapReason, AgentInstanceState, AgentJournalEntry, AgentMessage, AgentSendOutcome,
            ReadAgentParams, ReadAgentResponse, SendAgentParams, StartAgentParams, StopAgentParams,
        },
        idle::GetIdleParams,
    },
    error::{ErrorData, NotFoundReason, PreconditionReason},
    handshake::ImplementationInfo,
    ids::{AgentId, AgentInstanceId, AgentOperationId},
};
use serde_json::{Value, json};
use tokio::{
    process::{Child, Command},
    time::timeout,
};

#[path = "agents/acp.rs"]
mod acp;

const DEADLINE: Duration = Duration::from_secs(15);
const INSTANCE: &str = "test-instance";

struct Daemon {
    child: Child,
    client: DataClient,
    directory: tempfile::TempDir,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        // Let envd clean up a running agent when a test assertion unwinds.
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
    async fn new(definition: Value, byte_limits: Option<(u64, u64)>) -> Self {
        // Unix socket addresses have a small platform-specific length limit.
        let directory = tempfile::Builder::new()
            .prefix("ls-agent-")
            .tempdir_in("/tmp")
            .unwrap();
        let base = directory.path();
        fs::create_dir(base.join("work")).unwrap();
        fs::create_dir(base.join("state")).unwrap();
        let mut config = json!({"agents": [definition]});
        if let Some((message, backlog)) = byte_limits {
            config["maxMessageBytes"] = json!(message);
            config["maxUnacknowledgedBytes"] = json!(backlog);
        }
        fs::write(
            base.join("state/agents.json"),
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
            json!({
                "agentId":"peer", "displayName":"Scripted peer", "driver":"lines",
                "argv":["/bin/sh","-c",script]
            }),
            byte_limits,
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
                let options = ConnectOptions::new(ImplementationInfo::new("agent-test").unwrap())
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

    fn start_params(&self) -> StartAgentParams {
        let discovery = self.client.initialize_response();
        let agents = &discovery
            .capabilities
            .agent
            .as_ref()
            .expect("agent capability")
            .agents;
        assert_eq!(agents.len(), 1);
        StartAgentParams {
            agent_id: agents[0].agent_id.clone(),
            instance_id: AgentInstanceId::new(INSTANCE).unwrap(),
            cwd: Some(discovery.default_cwd.clone()),
        }
    }

    async fn send(&self, op: &str, data: &[u8]) -> Result<AgentSendOutcome, ClientError> {
        self.client
            .send_agent(&send_params(op, data))
            .await
            .map(|reply| reply.outcome)
    }

    async fn read(&self, after: u64, ack: Option<u64>, wait_ms: u64) -> ReadAgentResponse {
        self.client
            .read_agent(&ReadAgentParams {
                instance_id: AgentInstanceId::new(INSTANCE).unwrap(),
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
            .stop_agent(&StopAgentParams {
                instance_id: AgentInstanceId::new(INSTANCE).unwrap(),
            })
            .await
            .expect("stop tree");
        timeout(DEADLINE, async {
            loop {
                let page = self.read(after, Some(after), 1_000).await;
                match page.state {
                    AgentInstanceState::Stopped {} => return,
                    AgentInstanceState::Running {} | AgentInstanceState::Stopping {} => {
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

fn send_params(op: &str, data: &[u8]) -> SendAgentParams {
    SendAgentParams {
        instance_id: AgentInstanceId::new(INSTANCE).unwrap(),
        operation_id: AgentOperationId::new(op).unwrap(),
        data: AgentMessage::new(ByteChunk::from(data)).unwrap(),
    }
}

fn message(entry: &AgentJournalEntry) -> &[u8] {
    let AgentJournalEntry::Message { data, .. } = entry else {
        panic!("unexpected journal gap: {entry:?}")
    };
    data.as_bytes()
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
        .start_agent(&StartAgentParams {
            agent_id: AgentId::new("unconfigured").unwrap(),
            ..start.clone()
        })
        .await
        .unwrap_err();
    assert_eq!(
        error.protocol_error().unwrap().data,
        ErrorData::NotFound {
            reason: Some(NotFoundReason::UnknownAgent)
        }
    );

    daemon.client.start_agent(&start).await.expect("start");
    let replay = daemon
        .client
        .start_agent(&start)
        .await
        .expect("same reservation");
    assert_eq!(replay.state, AgentInstanceState::Running {});
    let conflict = daemon
        .client
        .start_agent(&StartAgentParams { cwd: None, ..start })
        .await
        .unwrap_err();
    assert_eq!(
        conflict.protocol_error().unwrap().data,
        ErrorData::FailedPrecondition {
            reason: PreconditionReason::AgentInstanceIdInUse,
        }
    );
    let idle = daemon.client.get_idle(&GetIdleParams {}).await.unwrap();
    assert_eq!((idle.idle_for_ms, idle.running_agent_count), (0, 1));
    let (first, sent) =
        tokio::join!(biased; daemon.read(0, None, 5_000), daemon.send("one", b"first"));
    assert_eq!(sent.unwrap(), AgentSendOutcome::Written);
    assert_eq!(first.entries.len(), 1);
    assert_eq!(message(&first.entries[0]), b"first");
    assert_eq!(daemon.read(0, None, 0).await.entries, first.entries);
    assert_eq!(
        daemon.send("one", b"first").await.unwrap(),
        AgentSendOutcome::Written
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
        AgentSendOutcome::Written
    );
    let second = daemon.read(1, Some(1), 5_000).await;
    assert_eq!(second.entries.len(), 1);
    assert_eq!(message(&second.entries[0]), b"second");
    let reread = daemon.read(0, None, 0).await;
    assert_eq!(
        reread.entries[0],
        AgentJournalEntry::Gap {
            from: 1,
            through: 1,
            reason: AgentGapReason::Acknowledged
        }
    );
    assert_eq!(reread.entries[1..], second.entries);
    daemon.stop(2).await;
    assert_eq!(
        daemon.send("one", b"first").await.unwrap(),
        AgentSendOutcome::Written
    );
    assert_eq!(
        daemon
            .client
            .get_idle(&GetIdleParams {})
            .await
            .unwrap()
            .running_agent_count,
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
        .start_agent(&daemon.start_params())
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
    assert!(matches!(drained.state, AgentInstanceState::Exited { .. }));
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
        .start_agent(&daemon.start_params())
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
        .start_agent(&daemon.start_params())
        .await
        .unwrap();
    let mut cursor = 0;
    let mut entries = Vec::new();
    timeout(DEADLINE, async {
        loop {
            let page = daemon.read(cursor, None, 1_000).await;
            entries.extend(page.entries);
            cursor = page.next;
            if let AgentInstanceState::Failed { error } = page.state {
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
        .read_agent(&ReadAgentParams {
            instance_id: AgentInstanceId::new(INSTANCE).unwrap(),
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
    daemon.client.start_agent(&start).await.unwrap();
    let operation = send_params("blocked", &vec![b'x'; 1024 * 1024]);
    let pending_client = daemon.client.clone();
    let pending_operation = operation.clone();
    let send = tokio::spawn(async move { pending_client.send_agent(&pending_operation).await });
    let page = daemon.read(0, None, 5_000).await;
    assert_eq!(message(&page.entries[0]), b"prefix-seen");
    assert!(!send.is_finished());
    fs::remove_file(daemon.directory.path().join("state/agents.json")).unwrap();
    daemon.restart_after_kill().await;
    assert!(send.await.unwrap().is_err());
    let catalog = daemon
        .client
        .initialize_response()
        .capabilities
        .agent
        .as_ref()
        .expect("old journals remain accessible");
    assert!(catalog.agents.is_empty());
    let restored = daemon.client.start_agent(&start).await.unwrap();
    assert_eq!(restored.state, AgentInstanceState::Interrupted {});
    let tail = daemon.read(0, None, 0).await;
    assert_eq!(tail.entries, page.entries);
    assert_eq!(tail.state, restored.state);
    assert_eq!(
        daemon.client.send_agent(&operation).await.unwrap().outcome,
        AgentSendOutcome::Unknown
    );
    let fresh = StartAgentParams {
        instance_id: AgentInstanceId::new("fresh-instance").unwrap(),
        ..start
    };
    let error = daemon.client.start_agent(&fresh).await.unwrap_err();
    assert_eq!(
        error.protocol_error().unwrap().data,
        ErrorData::NotFound {
            reason: Some(NotFoundReason::UnknownAgent)
        }
    );
    assert_eq!(
        daemon
            .client
            .get_idle(&GetIdleParams {})
            .await
            .unwrap()
            .running_agent_count,
        0
    );
}

#[tokio::test(flavor = "current_thread")]
async fn daemon_shutdown_stops_agents_through_the_graceful_stop_path() {
    let mut daemon = Daemon::script(
        "trap 'printf \"%s\\n\" terminated; exit 0' TERM; printf 'ready\\n'; sleep 30 & wait",
        None,
    )
    .await;
    let start = daemon.start_params();
    daemon.client.start_agent(&start).await.unwrap();
    let page = daemon.read(0, None, 5_000).await;
    assert_eq!(message(&page.entries[0]), b"ready");
    daemon.restart_after_terminate().await;
    let page = daemon.read(0, None, 0).await;
    assert_eq!(page.state, AgentInstanceState::Stopped {});
    let lines: Vec<_> = page.entries.iter().map(message).collect();
    assert_eq!(lines, [b"ready".as_slice(), b"terminated"]);
    assert_eq!(
        daemon.client.start_agent(&start).await.unwrap().state,
        AgentInstanceState::Stopped {}
    );
}
