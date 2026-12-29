use std::path::PathBuf;

use environment_protocol::{
    data::{
        platform::{ProcessTree, TerminationMode},
        secret::SecretVariable,
        server::*,
    },
    ids::{ServerInstanceId, ServerKey, ServerOperationId},
};
use serde_json::{Value, json};

use super::support::{Daemon, ObservedProcess};

pub(super) fn catalog() -> Value {
    let path = PathBuf::from(std::env::var_os("SystemRoot").unwrap())
        .join("System32/WindowsPowerShell/v1.0");
    let script = r#"
        $ErrorActionPreference = 'Stop'
        [Console]::Error.WriteLine('server ready')
        while ($null -ne ($line = [Console]::ReadLine())) {
            if ($line -eq 'spawn') {
                $start = New-Object System.Diagnostics.ProcessStartInfo
                $start.FileName = Join-Path $PSHOME 'powershell.exe'
                $start.Arguments = '-NoProfile -NonInteractive -Command Start-Sleep -Seconds 120'
                $start.UseShellExecute = $false
                $start.CreateNoWindow = $true
                $child = [Diagnostics.Process]::Start($start)
                [Console]::WriteLine($child.Id)
            } elseif ($line -eq 'check-secret') {
                [Console]::WriteLine(($env:LS_TEST_TOKEN -ceq 'fixture-token'))
            } else {
                [Console]::WriteLine(($env:LIGHTSPEED_SERVER_KEY + '|' + $line))
            }
        }
    "#;
    let command = json!({
        "command": "powershell",
        "args": ["-NoLogo", "-NoProfile", "-NonInteractive", "-Command", script],
        "env": {"Path": path},
    });
    json!({"agentServers": {"peer": command}, "mcpServers": {"peer": command}})
}

pub(super) async fn round_trip(daemon: &mut Daemon) {
    let initialized = daemon.client.initialize_response();
    let capabilities = initialized.capabilities.server.as_ref().unwrap();
    assert_eq!(capabilities.tree, ProcessTree::WindowsJobObject);
    assert_eq!(capabilities.termination, TerminationMode::ImmediateKill);
    assert_eq!(initialized.limits.server.as_ref().unwrap().stop_grace_ms, 0);
    let [agent, mcp] = capabilities.servers.as_slice() else {
        panic!("expected one configured server per driver: {capabilities:?}");
    };
    assert_eq!(agent.driver.as_str(), "acp");
    assert_eq!(mcp.driver.as_str(), "mcp");

    let agent_id = ServerInstanceId::new("windows-agent-smoke").unwrap();
    let mut agent_start = StartServerParams::named(
        agent.driver.clone(),
        agent.name.clone(),
        agent_id.clone(),
        Some(daemon.path("")),
    );
    agent_start.secret_env.insert(
        "LS_TEST_TOKEN".into(),
        SecretVariable::value("fixture-token"),
    );
    let mcp_start = StartServerParams {
        driver: mcp.driver.clone(),
        name: mcp.name.clone(),
        instance: ServerInstanceSelection::Key {
            reuse_only: false,
            key: ServerKey::new("windows-mcp-smoke").unwrap(),
            start_id: ServerOperationId::new("start").unwrap(),
            idle_stop_ms: 60_000,
        },
        release: JournalRelease::Timed,
        cwd: None,
        env: Default::default(),
        secret_env: Default::default(),
        secret_files: None,
    };
    let started = daemon.client.start_server(&agent_start).await.unwrap();
    assert_eq!(started.state, ServerInstanceState::Running {});
    let echo = send(daemon, &agent_id, "echo", b"hello").await;
    assert!(!echo.replayed);
    assert!(send(daemon, &agent_id, "echo", b"hello").await.replayed);
    let page = read(daemon, &agent_id, echo.written_after).await;
    assert_eq!(message(&page), b"|hello\r");
    let probe = send(daemon, &agent_id, "check", b"check-secret").await;
    let page = read(daemon, &agent_id, probe.written_after).await;
    assert_eq!(message(&page), b"True\r");
    daemon
        .client
        .stop_server(&StopServerParams {
            instance_id: agent_id.clone(),
        })
        .await
        .unwrap();
    let stopped = read(daemon, &agent_id, page.next).await;
    assert_eq!(stopped.state, ServerInstanceState::Stopped {});
    assert_eq!(stopped.stderr.unwrap().data.as_slice(), b"server ready\r\n");

    let started = daemon.client.start_server(&mcp_start).await.unwrap();
    assert_eq!(started.state, ServerInstanceState::Running {});
    let mcp_id = started.keyed.unwrap().instance_id;
    let echo = send(daemon, &mcp_id, "echo", b"hello").await;
    assert_eq!(
        message(&read(daemon, &mcp_id, echo.written_after).await),
        b"windows-mcp-smoke|hello\r"
    );
    let spawn = send(daemon, &mcp_id, "spawn", b"spawn").await;
    let page = read(daemon, &mcp_id, spawn.written_after).await;
    let pid = std::str::from_utf8(message(&page))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let child = ObservedProcess::open(pid);
    assert!(child.alive());
    daemon.restart().await;
    child.dead().await;
    let recovered = read(daemon, &mcp_id, spawn.written_after).await;
    assert_eq!(recovered.state, ServerInstanceState::Interrupted {});
    assert_eq!(message(&recovered), message(&page));
    assert!(send(daemon, &mcp_id, "spawn", b"spawn").await.replayed);
}

async fn send(daemon: &Daemon, id: &ServerInstanceId, op: &str, body: &[u8]) -> SendServerResponse {
    let receipt = daemon
        .client
        .send_server(&SendServerParams {
            instance_id: id.clone(),
            operation_id: ServerOperationId::new(op).unwrap(),
            data: ServerMessage::new(body.into()).unwrap(),
        })
        .await
        .unwrap();
    assert_eq!(receipt.outcome, ServerSendOutcome::Written);
    receipt
}

async fn read(daemon: &Daemon, id: &ServerInstanceId, after: u64) -> ReadServerResponse {
    daemon
        .client
        .read_server(&ReadServerParams {
            instance_id: id.clone(),
            after,
            ack: None,
            max_entries: 4,
            wait_ms: 5_000,
            stderr_tail_bytes: 256,
        })
        .await
        .unwrap()
}

fn message(page: &ReadServerResponse) -> &[u8] {
    let [ServerJournalEntry::Message { data, .. }] = page.entries.as_slice() else {
        panic!("expected one journal message: {page:?}");
    };
    data.as_bytes()
}
