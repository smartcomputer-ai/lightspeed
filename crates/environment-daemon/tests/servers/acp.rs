//! Set LIGHTSPEED_TEST_ACP_ARGV to a ready-to-use, authenticated ACP v1
//! executable and its arguments as a JSON array. This trial drives two turns
//! through the production driver and a fresh envd journal.

use super::*;
use ::acp::{AcpCommand, AcpDriver, AcpFact, AcpTextRole, project_text};

async fn send_command(daemon: &Daemon, command: AcpCommand, input: &[String]) {
    assert_eq!(
        daemon
            .send(&command.operation_id, &command.encode(input).unwrap())
            .await
            .unwrap(),
        ServerSendOutcome::Written,
    );
}

struct Peer {
    driver: AcpDriver,
    cursor: u64,
}

impl Peer {
    async fn until(&mut self, daemon: &Daemon, wanted: impl Fn(&AcpFact) -> bool) -> String {
        timeout(Duration::from_secs(180), async {
            let mut text = String::new();
            loop {
                let page = daemon.read(self.cursor, Some(self.cursor), 1_000).await;
                let mut complete = false;
                for entry in &page.entries {
                    let line = message(entry);
                    let step = self.driver.receive(line).expect("valid ACP frame");
                    for command in step.commands {
                        send_command(daemon, command, &[]).await;
                    }
                    for fact in step.facts {
                        match &fact {
                            AcpFact::RequestFailed {
                                method,
                                code,
                                message,
                            } => panic!("ACP {method} failed ({code}): {message}"),
                            AcpFact::PermissionRequested(_) => {
                                panic!("unexpected permission request in text-only trial")
                            }
                            AcpFact::Update { replay: false } => {
                                if let Some(chunk) = project_text(line).unwrap()
                                    && chunk.role == AcpTextRole::Assistant
                                {
                                    text.push_str(&chunk.text);
                                }
                            }
                            _ => {}
                        }
                        complete |= wanted(&fact);
                    }
                }
                self.cursor = page.next;
                if complete {
                    return text;
                }
                assert!(
                    matches!(page.state, ServerInstanceState::Running {}),
                    "unexpected agent state {:?}",
                    page.state
                );
            }
        })
        .await
        .expect("ACP request deadline")
    }
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires an installed, authenticated ACP v1 agent; consumes two model turns"]
async fn preinstalled_agent_completes_an_acp_prompt_through_envd() {
    let argv: Vec<String> = serde_json::from_str(
        &std::env::var("LIGHTSPEED_TEST_ACP_ARGV")
            .expect("set LIGHTSPEED_TEST_ACP_ARGV to a JSON launch argv"),
    )
    .expect("JSON argv");
    assert!(!argv.is_empty(), "at least the executable is required");
    let daemon = Daemon::new(
        json!({"agentServers": {"trial": {
            "displayName": "Compatibility trial", "command": argv[0], "args": argv[1..]
        }}}),
        None,
    )
    .await;
    let start = daemon.start_params();
    let cwd = start.cwd.as_ref().unwrap().to_native();
    daemon
        .client
        .start_server(&start)
        .await
        .expect("launch ACP agent");
    let mut peer = Peer {
        driver: AcpDriver::default(),
        cursor: 0,
    };
    send_command(&daemon, peer.driver.initialize().unwrap(), &[]).await;
    peer.until(&daemon, |fact| matches!(fact, AcpFact::Initialized { .. }))
        .await;
    send_command(&daemon, peer.driver.open(&cwd, None).unwrap(), &[]).await;
    peer.until(&daemon, |fact| {
        matches!(
            fact,
            AcpFact::ConversationBound {
                restored: false,
                ..
            }
        )
    })
    .await;
    let token = format!(
        "LIGHTSPEED_{}",
        daemon
            .directory
            .path()
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .trim_start_matches("ls-server-")
    );
    let done = |fact: &AcpFact| matches!(fact,AcpFact::PromptEnded {stop_reason, ..} if stop_reason == "end_turn");
    let first = format!(
        "Remember the identifier {token} for my next question. Respond with exactly READY. Use no tools."
    );
    send_command(&daemon, peer.driver.prompt().unwrap(), &[first]).await;
    assert_eq!(peer.until(&daemon, done).await.trim(), "READY");
    let second = "What identifier did I ask you to remember? Reply with exactly the identifier and use no tools.";
    send_command(&daemon, peer.driver.prompt().unwrap(), &[second.into()]).await;
    assert_eq!(peer.until(&daemon, done).await.trim(), token);
    daemon.stop(peer.cursor).await;
}
