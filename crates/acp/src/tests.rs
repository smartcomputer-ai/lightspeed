use super::*;
use harness::external::ExternalConfigValue as ConfigValue;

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
    driver
        .receive(&response(
            &req,
            json!({"protocolVersion":1,"agentCapabilities":{"loadSession":true},
        "authMethods":[{"id":"account"}]}),
        ))
        .unwrap();
    driver
}
pub(crate) fn ready() -> AcpDriver {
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
    let command = driver.prompt().unwrap();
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
    let second = driver.prompt().unwrap();
    assert_eq!(second, replay.prompt().unwrap());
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
    driver.prompt().unwrap();
    assert_eq!(
        driver.receive(&update("prior", "new")).unwrap().facts,
        [AcpFact::Update { replay: false }]
    );
}

#[test]
fn decisions_and_cancel_keep_numeric_and_string_permissions_distinct() {
    let mut driver = ready();
    let cmd = driver.prompt().unwrap();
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
            stop_reason: "cancelled".into(),
            cancelled: true,
        }]
    );
}

#[test]
fn unknown_delivery_interrupts_once_and_late_completion_cannot_revive_work() {
    let mut driver = ready();
    let cmd = driver.prompt().unwrap();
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
    assert!(driver.prompt().is_err());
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
        [AcpFact::RequestFailed {
            method: AcpMethod::NewSession,
            code: -32000,
            ..
        }]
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

#[test]
fn config_options_follow_the_bound_conversation_and_setter_acknowledgements() {
    let mut driver = AcpDriver::default();
    let init = driver.initialize().unwrap();
    assert_eq!(
        init.frame["params"]["clientCapabilities"]["session"]["configOptions"],
        json!({"boolean":{}})
    );
    driver
        .receive(&response(
            &init,
            json!({"protocolVersion":1,"agentCapabilities":{"loadSession":true}}),
        ))
        .unwrap();
    let open = driver.open("/work", Some("s")).unwrap();
    let flag = json!({"id":"my.flag","name":"Flag","type":"boolean","currentValue":false});
    let model = json!({"id":"backend","category":"model","name":"Model","type":"select","currentValue":"a",
        "options":[{"group":"local","name":"Local","options":[{"value":"a","name":"A"},{"value":"b","name":"B"}]}]});
    driver
        .receive(&response(
            &open,
            json!({"configOptions":[model,flag,{"id":"future","type":"slider"}]}),
        ))
        .unwrap();
    assert_eq!(driver.config_options().len(), 2);
    let b = ConfigValue::String("b".into());
    assert_eq!(
        driver
            .set_config_option("backend", &ConfigValue::Boolean(true))
            .unwrap_err(),
        AcpError::ConfigOption
    );
    let set = driver.set_config_option("backend", &b).unwrap();
    assert_eq!(
        set.frame["params"],
        json!({"sessionId":"s","configId":"backend","value":"b"})
    );
    assert!(matches!(driver.prompt(), Err(AcpError::Phase(_))));
    let ack = response(&set, json!({"configOptions":[flag]}));
    let mut restored: AcpDriver =
        serde_json::from_slice(&serde_json::to_vec(&driver).unwrap()).unwrap();
    assert_eq!(
        driver.receive(&ack).unwrap().facts,
        [AcpFact::ConfigOptionSet]
    );
    restored.receive(&ack).unwrap();
    assert_eq!(driver, restored);
    assert_eq!(
        driver.set_config_option("backend", &b).unwrap_err(),
        AcpError::ConfigOption
    );
    let set = driver
        .set_config_option("my.flag", &ConfigValue::Boolean(true))
        .unwrap();
    assert_eq!(
        set.frame["params"],
        json!({"sessionId":"s","configId":"my.flag","type":"boolean","value":true})
    );
    driver.receive(&bytes(json!({"jsonrpc":"2.0","id":set.frame["id"],"error":{"code":-32602,"message":"unavailable"}}))).unwrap();
    driver.prompt().unwrap();
    let update = bytes(
        json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{
            "sessionUpdate":"config_option_update","configOptions":[model]
        }}}),
    );
    driver.receive(&update).unwrap();
    assert_eq!(driver.config_options()[0].id, "backend");
    assert_eq!(driver.config_options().len(), 1);
}

#[test]
fn setting_catalogs_bound_checkpoint_size_and_discard_ambiguous_controls() {
    let raw = json!({"id":"flag","name":"Flag","type":"boolean","currentValue":true});
    let another = json!({"id":"flag","name":"Other","type":"boolean","currentValue":false});
    let mut large = raw.clone();
    large["name"] = json!("x".repeat(128 * 1024));
    assert_eq!(
        config_options::supported_options(&[large]),
        config_options::Catalog::TooLarge
    );
    assert_eq!(
        config_options::supported_options(&[raw, another]),
        config_options::Catalog::Options(vec![])
    );
}

#[test]
fn journal_checkpoints_send_options_only_when_the_harness_replaces_them() {
    let mut previous = ready();
    let notify = |options| {
        bytes(
            json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{
                "sessionUpdate":"config_option_update","configOptions":options
            }}}),
        )
    };
    previous
        .receive(&notify(
            json!([{"type":"boolean","id":"preview","name":"Preview","currentValue":false}]),
        ))
        .unwrap();
    let mut poll = previous.clone();
    poll.clear_config_checkpoint();
    assert!(
        serde_json::to_value(&poll)
            .unwrap()
            .get("config_options")
            .is_none()
    );
    poll.receive(&update("s", "hello")).unwrap();
    assert!(
        serde_json::to_value(&poll)
            .unwrap()
            .get("config_options")
            .is_none()
    );
    poll.inherit_config_options(&mut previous);
    assert_eq!(poll.config_options().len(), 1);
    let mut empty = poll.clone();
    empty.clear_config_checkpoint();
    empty.receive(&notify(json!([]))).unwrap();
    empty.inherit_config_options(&mut poll);
    assert_eq!(
        serde_json::to_value(&empty).unwrap()["config_options"],
        json!({"Options":[]})
    );
}

#[test]
fn steering_requires_an_advertised_active_turn_only_policy() {
    for (agent, version, supported, expected) in [
        ("@agentclientprotocol/codex-acp", "2.3.9", true, false),
        ("@agentclientprotocol/codex-acp", "2.4.0-rc.1", true, false),
        ("@agentclientprotocol/codex-acp", "2.4.0", true, true),
        (
            "@agentclientprotocol/claude-agent-acp",
            "0.64.2",
            true,
            false,
        ),
        (
            "@agentclientprotocol/claude-agent-acp",
            "0.112.0",
            true,
            true,
        ),
        (
            "@agentclientprotocol/claude-agent-acp",
            "0.112.0",
            false,
            false,
        ),
        ("custom", "1.0.0", true, false),
    ] {
        let init = json!({"agentInfo":{"name":agent,"version":version},"_meta":{"steering":{"supported":supported}}});
        assert_eq!(steering::supports_active_turn_steering(&init), expected);
    }
    let mut driver = ready();
    driver.prompt().unwrap();
    assert!(matches!(driver.steer(), Err(AcpError::Unsupported(_))));
}

/// A bound conversation with an agent that supports active-turn steering.
pub(crate) fn steerable() -> AcpDriver {
    let mut driver = AcpDriver::default();
    let init = driver.initialize().unwrap();
    let result = json!({"protocolVersion":1,"_meta":{"steering":{"supported":true,"idleBehaviors":["promptRequired"]}}});
    driver.receive(&response(&init, result)).unwrap();
    assert!(driver.supports_steering());
    let open = driver.open("/work", None).unwrap();
    driver
        .receive(&response(&open, json!({"sessionId":"s"})))
        .unwrap();
    driver
}

#[test]
fn steering_replies_are_correlated_across_prompt_completion_and_replay() {
    let mut driver = steerable();
    assert!(matches!(driver.steer(), Err(AcpError::Phase(_))));
    let prompt = driver.prompt().unwrap();
    let (first_id, first) = driver.steer().unwrap();
    let encoded: Value =
        serde_json::from_slice(&first.encode(&["focus on the tests".into()]).unwrap()).unwrap();
    assert_eq!(
        encoded,
        json!({
            "jsonrpc":"2.0", "id":first_id, "method":"_session/steering",
            "params":{"sessionId":"s","prompt":[{"type":"text","text":"focus on the tests"}],
                      "_meta":{"steering":{"idleBehavior":"promptRequired"}}}
        })
    );
    let (second_id, second) = driver.steer().unwrap();
    let (third_id, _) = driver.steer().unwrap();
    let checkpoint = serde_json::to_string(&driver).unwrap();
    let mut restored = serde_json::from_str::<AcpDriver>(&checkpoint).unwrap();
    for d in [&mut driver, &mut restored] {
        let rejected = bytes(
            json!({"jsonrpc":"2.0","id":third_id,"error":{"code":-32602,"message":"invalid input"}}),
        );
        assert_eq!(
            d.receive(&rejected).unwrap().facts,
            [AcpFact::SteeringRejected {
                request_id: third_id,
                reason: "invalid input (-32602)".into()
            }]
        );
        assert_eq!(
            d.receive(&response(&first, json!({"outcome":"injected"})))
                .unwrap()
                .facts,
            [AcpFact::SteeringAccepted {
                request_id: first_id
            }]
        );
        assert!(d.cancel().is_ok());
        assert!(matches!(d.steer(), Err(AcpError::Phase(_))));
        assert!(matches!(
            d.receive(&response(&prompt, json!({"stopReason":"cancelled"})))
                .unwrap()
                .facts
                .as_slice(),
            [AcpFact::PromptEnded {
                cancelled: true,
                ..
            }]
        ));
        assert!(matches!(d.prompt(), Err(AcpError::Phase(_))));
        assert!(
            matches!(d.receive(&response(&second, json!({"outcome":"promptRequired","reason":"noRunningTurn"}))).unwrap().facts.as_slice(),
            [AcpFact::SteeringRejected {request_id, ..}] if *request_id == second_id)
        );
        assert!(!d.has_pending_steers());
        d.prompt().unwrap();
    }
    assert_eq!(driver, restored);
}

#[test]
fn permissions_name_their_single_use_allow_and_reject_options() {
    let mut driver = ready();
    driver.prompt().unwrap();
    let mut permission = permission(&mut driver, json!(3));
    assert_eq!(permission.allow_once(), Some("once"));
    assert_eq!(permission.reject_once(), None);
    permission.options.push(AcpPermissionOption {
        option_id: "never".into(),
        kind: "reject_always".into(),
        name: "Never".into(),
    });
    permission.options.push(AcpPermissionOption {
        option_id: "no".into(),
        kind: "reject_once".into(),
        name: "No".into(),
    });
    assert_eq!(permission.reject_once(), Some("no"));
}
