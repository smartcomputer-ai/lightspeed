use super::*;

fn bytes(frame: Value) -> Vec<u8> {
    serde_json::to_vec(&frame).unwrap()
}
fn response(command: &AcpCommand, result: Value) -> Vec<u8> {
    bytes(json!({"jsonrpc":"2.0","id":command.frame["id"],"result":result}))
}
fn update(session: &str, text: &str) -> Vec<u8> {
    bytes(
        json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":session,"update":{
            "sessionUpdate":"agent_message_chunk","messageId":"answer","content":{"type":"text","text":text}
        }}}),
    )
}
fn initialized() -> AcpDriver {
    let mut driver = AcpDriver::default();
    let req = driver.initialize().unwrap();
    assert_eq!(req.frame["params"]["clientCapabilities"], json!({}));
    driver
        .receive(&response(
            &req,
            json!({"protocolVersion":1,"agentCapabilities":{"loadSession":true},
        "authMethods":[{"id":"account"}]}),
        ))
        .unwrap();
    driver
}
fn ready() -> AcpDriver {
    let mut driver = initialized();
    let cmd = driver.open("/work", None).unwrap();
    driver
        .receive(&response(&cmd, json!({"sessionId":"s"})))
        .unwrap();
    driver
}
fn permission(driver: &mut AcpDriver, id: Value) -> AcpPermission {
    let req = bytes(
        json!({"jsonrpc":"2.0","id":id,"method":"session/request_permission","params":{
        "sessionId":"s","toolCall":{"toolCallId":"edit1","title":"Edit file"},
        "options":[{"optionId":"once","name":"Allow once","kind":"allow_once"}]}}),
    );
    let transition = driver.receive(&req).unwrap();
    let [AcpFact::PermissionRequested(permission)] = transition.facts.as_slice() else {
        panic!("permission fact")
    };
    permission.clone()
}

#[test]
fn two_turns_replay_identically_from_checkpoint_and_keep_native_text_out_of_state() {
    let mut driver = ready();
    let command = driver.prompt("first").unwrap();
    let line = update("s", "first answer");
    assert_eq!(
        driver.receive(&line).unwrap().facts,
        [AcpFact::Update { replay: false }]
    );
    assert_eq!(project_text(&line).unwrap().unwrap().text, "first answer");
    let checkpoint = serde_json::to_vec(&driver).unwrap();
    assert!(
        !String::from_utf8(checkpoint.clone())
            .unwrap()
            .contains("first answer")
    );
    let mut replay: AcpDriver = serde_json::from_slice(&checkpoint).unwrap();
    let ended = response(&command, json!({"stopReason":"end_turn"}));
    assert_eq!(
        driver.receive(&ended).unwrap(),
        replay.receive(&ended).unwrap()
    );
    let second = driver.prompt("second").unwrap();
    assert_eq!(second, replay.prompt("second").unwrap());
    assert_ne!(command.operation_id, second.operation_id);
    assert_eq!(second.frame["params"]["sessionId"], "s");
    let output = update("s", "second answer");
    assert_eq!(
        driver.receive(&output).unwrap(),
        replay.receive(&output).unwrap()
    );
    let end = response(&second, json!({"stopReason":"max_tokens"}));
    assert_eq!(driver.receive(&end).unwrap(), replay.receive(&end).unwrap());
    assert_eq!(driver, replay);
}

#[test]
fn load_replay_is_identified_until_the_corresponding_response() {
    let mut driver = initialized();
    let cmd = driver.open("/work", Some("prior")).unwrap();
    assert_eq!(
        driver.receive(&update("prior", "saved")).unwrap().facts,
        [AcpFact::Update { replay: true }]
    );
    assert!(driver.receive(&update("other", "wrong session")).is_err());
    assert_eq!(
        driver.receive(&response(&cmd, json!({}))).unwrap().facts,
        [AcpFact::ConversationBound {
            session_id: "prior".into(),
            restored: true
        }]
    );
    driver.prompt("continue").unwrap();
    assert_eq!(
        driver.receive(&update("prior", "new")).unwrap().facts,
        [AcpFact::Update { replay: false }]
    );
}

#[test]
fn decisions_and_cancel_keep_numeric_and_string_permissions_distinct() {
    let mut driver = ready();
    let cmd = driver.prompt("task").unwrap();
    let numeric = permission(&mut driver, json!(2));
    let string = permission(&mut driver, json!("2"));
    assert_eq!(
        driver
            .decide(&numeric.request_id, Some("anything"))
            .unwrap_err(),
        AcpError::Permission
    );
    let decision = driver.decide(&numeric.request_id, Some("once")).unwrap();
    assert_eq!(
        decision.frame,
        json!({"jsonrpc":"2.0","id":2,"result":{"outcome":{"outcome":"selected","optionId":"once"}}})
    );
    let step = driver.cancel().unwrap();
    assert_eq!(step.commands[0].frame["method"], "session/cancel");
    assert_eq!(
        step.commands[1].frame,
        json!({"jsonrpc":"2.0","id":"2","result":{"outcome":{"outcome":"cancelled"}}})
    );
    assert_eq!(
        step.facts,
        [AcpFact::PermissionExpired {
            request_id: string.request_id.clone()
        }]
    );
    assert_eq!(
        driver.decide(&string.request_id, None).unwrap_err(),
        AcpError::Permission
    );
    assert!(driver.cancel().unwrap().commands.is_empty());
    assert_eq!(
        driver
            .receive(&response(&cmd, json!({"stopReason":"cancelled"})))
            .unwrap()
            .facts,
        [AcpFact::PromptEnded {
            stop_reason: "cancelled".into()
        }]
    );
}

#[test]
fn unknown_delivery_interrupts_once_and_late_completion_cannot_revive_work() {
    let mut driver = ready();
    let cmd = driver.prompt("task").unwrap();
    let pending = permission(&mut driver, json!(7));
    assert_eq!(
        driver.interrupt().facts,
        [
            AcpFact::PermissionExpired {
                request_id: pending.request_id
            },
            AcpFact::Interrupted {
                prompt_active: true
            }
        ]
    );
    assert_eq!(driver.interrupt(), AcpTransition::default());
    assert_eq!(
        driver
            .receive(&response(&cmd, json!({"stopReason":"end_turn"})))
            .unwrap(),
        AcpTransition::default()
    );
    assert!(driver.prompt("task").is_err());
}

#[test]
fn unsupported_methods_get_rpc_errors_and_failed_setup_can_authenticate_then_retry() {
    let mut d = initialized();
    let new = d.open("/work", None).unwrap();
    let error = bytes(
        json!({"jsonrpc":"2.0","id":new.frame["id"],"error":{"code":-32000,"message":"login required"}}),
    );
    assert!(matches!(
        &d.receive(&error).unwrap().facts[..],
        [AcpFact::RequestFailed { code: -32000, .. }]
    ));
    assert!(d.authenticate("other").is_err());
    let auth = d.authenticate("account").unwrap();
    assert_eq!(
        d.receive(&response(&auth, json!({}))).unwrap().facts,
        [AcpFact::Authenticated]
    );
    let new = d.open("/work", None).unwrap();
    d.receive(&response(&new, json!({"sessionId":"bound"})))
        .unwrap();
    let unknown = bytes(json!({"jsonrpc":"2.0","id":"r","method":"terminal/create","params":{}}));
    assert_eq!(
        d.receive(&unknown).unwrap().commands[0].frame["error"]["code"],
        -32601
    );
    let extension = bytes(json!({"jsonrpc":"2.0","method":"_progress","params":{}}));
    assert_eq!(d.receive(&extension).unwrap(), AcpTransition::default());
}
