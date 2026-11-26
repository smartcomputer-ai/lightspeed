//! Opt-in compatibility trial for an operator-provided ACP v1 agent.
//! Set LIGHTSPEED_TEST_ACP_ARGV to a JSON array containing its executable and
//! arguments. The agent inherits the operator's ready-to-use authentication.

use super::*;

/// Minimal ACP v1 client for the compatibility trial. Each request is written
/// once and the responses are read through the same journal as scripted peers.
async fn request(
    daemon: &Daemon,
    cursor: &mut u64,
    id: u64,
    method: &str,
    params: Value,
    transcript: &mut String,
) -> Value {
    let frame = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
    assert_eq!(
        daemon
            .send(
                &format!("request-{id}"),
                &serde_json::to_vec(&frame).unwrap()
            )
            .await
            .unwrap(),
        AgentSendOutcome::Written,
    );
    timeout(Duration::from_secs(180), async {
        loop {
            let page = daemon.read(*cursor, Some(*cursor), 1_000).await;
            let mut response = None;
            for entry in &page.entries {
                let frame: Value = serde_json::from_slice(message(entry)).expect("ACP frame");
                if let Some(server_method) = frame["method"].as_str() {
                    if let Some(server_id) = frame.get("id") {
                        panic!("unexpected agent request {server_method} ({server_id}) during text-only trial");
                    }
                    if server_method == "session/update" {
                        let update = &frame["params"]["update"];
                        if update["sessionUpdate"] == "agent_message_chunk" && update["content"]["type"] == "text" {
                            transcript.push_str(update["content"]["text"].as_str().expect("text chunk"));
                        }
                    }
                } else if frame["id"] == id {
                    if let Some(err) = frame.get("error") {
                        panic!("ACP {method} failed: {}", err["message"]);
                    }
                    response = Some(frame.get("result").expect("ACP result").clone());
                }
            }
            *cursor = page.next;
            if let Some(result) = response {
                return result;
            }
            assert!(matches!(page.state, AgentInstanceState::Running {}), "agent exited before {method} completed: {:?}", page.state);
        }
    }).await.unwrap_or_else(|_| panic!("ACP {method} deadline"))
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires an installed, authenticated ACP v1 agent; consumes one model turn"]
async fn preinstalled_agent_completes_an_acp_prompt_through_envd() {
    let argv: Vec<String> = serde_json::from_str(
        &std::env::var("LIGHTSPEED_TEST_ACP_ARGV")
            .expect("set LIGHTSPEED_TEST_ACP_ARGV to a JSON launch argv"),
    )
    .expect("JSON argv");
    assert!(!argv.is_empty(), "at least the executable is required");
    let daemon = Daemon::new(
        json!({
            "agentId":"trial", "displayName":"Compatibility trial", "driver":"acp", "argv":argv
        }),
        None,
    )
    .await;
    let start = daemon.start_params();
    let cwd = start.cwd.as_ref().unwrap().to_native();
    daemon
        .client
        .start_agent(&start)
        .await
        .expect("launch ACP agent");
    let mut cursor = 0;
    let mut transcript = String::new();
    let init = request(&daemon, &mut cursor, 1, "initialize", json!({
        "protocolVersion":1, "clientCapabilities":{}, "clientInfo":{"name":"lightspeed-trial","version":"1"}
    }), &mut transcript).await;
    assert_eq!(init["protocolVersion"], 1);
    let new = request(
        &daemon,
        &mut cursor,
        2,
        "session/new",
        json!({
            "cwd":cwd,"mcpServers":[]
        }),
        &mut transcript,
    )
    .await;
    let session_id = new["sessionId"].as_str().expect("ACP session id");
    let done = request(&daemon, &mut cursor, 3, "session/prompt", json!({
        "sessionId":session_id,
        "prompt":[{"type":"text","text":"Reply with exactly LIGHTSPEED_AGENT_OK as plain text. Use no tools."}]
    }), &mut transcript).await;
    assert_eq!(done["stopReason"], "end_turn");
    assert_eq!(transcript.trim(), "LIGHTSPEED_AGENT_OK");
    daemon.stop(cursor).await;
}
