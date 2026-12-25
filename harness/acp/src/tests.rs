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
        ("pi-acp", "0.0.35", true, false),
        ("pi-acp", "0.0.36-rc.1", true, false),
        ("pi-acp", "0.0.36", true, true),
        ("pi-acp", "0.0.36", false, false),
        ("custom", "1.0.0", true, false),
    ] {
        let init = json!({"agentInfo":{"name":agent,"version":version},"_meta":{"steering":{"supported":supported}}});
        assert_eq!(
            steering::supports_active_turn_steering(&init),
            expected,
            "{agent} {version} supported={supported}"
        );
    }
    let incompatible = json!({
        "agentInfo": {"name":"pi-acp","version":"0.0.36"},
        "_meta": {"steering":{"supported":true,"idleBehaviors":["startedNewTurn"]}}
    });
    assert!(!steering::supports_active_turn_steering(&incompatible));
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

/// The form codex-acp's `buildUserInputSchema` builds for one question with
/// options (plus its own-answer note field) and one free-text question.
fn codex_question_schema(required: bool) -> Value {
    let mut schema = json!({"type":"object","properties":{
        "question_0":{"type":"string","title":"Which environment?","_meta":{"codex":{"isOther":true,"isSecret":false}},
            "oneOf":[
                {"const":"Staging","title":"Staging"},
                {"const":"Production","title":"Production","description":"Live traffic"},
                {"const":"None of the above","title":"None of the above","description":"Provide a different answer in the note field."}]},
        "question_0_note":{"type":"string","title":"Additional answer or note",
            "_meta":{"codex":{"questionId":"question_0","role":"user_note","isSecret":false}}},
        "question_1":{"type":"string","title":"Anything else?","_meta":{"codex":{"isOther":false,"isSecret":false}}}
    }});
    if required {
        schema["required"] = json!(["question_0", "question_0_note", "question_1"]);
    }
    schema
}
fn elicit(id: Value, params: Value) -> Vec<u8> {
    bytes(json!({"jsonrpc":"2.0","id":id,"method":"elicitation/create","params":params}))
}
fn form_params(meta: Value, schema: Value) -> Value {
    json!({"sessionId":"s","mode":"form","message":"Codex needs your input.","requestedSchema":schema,"_meta":meta})
}
fn simple_form() -> Value {
    form_params(
        json!(null),
        json!({"type":"object","properties":{"a":{"type":"string"}}}),
    )
}
fn requested(driver: &mut AcpDriver, id: Value, params: Value) -> AcpElicitation {
    let transition = driver.receive(&elicit(id, params)).unwrap();
    assert!(transition.commands.is_empty(), "{transition:?}");
    let [AcpFact::ElicitationRequested(form)] = transition.facts.as_slice() else {
        panic!("elicitation fact: {transition:?}")
    };
    form.clone()
}
fn accept(entries: Value) -> AcpElicitationResponse {
    AcpElicitationResponse::Accept {
        content: serde_json::from_value(entries).unwrap(),
    }
}
fn cancel_reply(id: Value) -> Value {
    json!({"jsonrpc":"2.0","id":id,"result":{"action":"cancel"}})
}

#[test]
fn initialize_advertises_form_elicitation_but_not_url() {
    let init = AcpDriver::default().initialize().unwrap();
    assert_eq!(
        init.frame["params"]["clientCapabilities"],
        json!({"session":{"configOptions":{"boolean":{}}},"elicitation":{"form":{}}})
    );
}

#[test]
fn async_codex_questions_become_a_detached_form_in_declared_order() {
    let mut driver = ready();
    driver.prompt().unwrap();
    let form = requested(
        &mut driver,
        json!(9),
        form_params(
            json!({"codex":{"delivery":"async"}}),
            codex_question_schema(false),
        ),
    );
    let choice = |value: &str| AcpChoice {
        value: value.into(),
        label: Some(value.into()),
    };
    let text = AcpFieldKind::Text {
        min_length: None,
        max_length: None,
    };
    assert_eq!(
        form,
        AcpElicitation {
            request_id: AcpRequestId::Number(9),
            message: "Codex needs your input.".into(),
            detached: true,
            fields: vec![
                AcpFormField {
                    id: "question_0".into(),
                    title: Some("Which environment?".into()),
                    description: None,
                    required: false,
                    kind: AcpFieldKind::Choice {
                        options: vec![
                            choice("Staging"),
                            choice("Production"),
                            choice("None of the above")
                        ],
                        multiple: false,
                    },
                    note_for: None,
                },
                AcpFormField {
                    id: "question_0_note".into(),
                    title: Some("Additional answer or note".into()),
                    description: None,
                    required: false,
                    kind: text.clone(),
                    note_for: Some("question_0".into()),
                },
                AcpFormField {
                    id: "question_1".into(),
                    title: Some("Anything else?".into()),
                    description: None,
                    required: false,
                    kind: text,
                    note_for: None,
                },
            ],
        }
    );
    // Pending state keeps validation rules, not display text.
    let checkpoint = serde_json::to_string(&driver).unwrap();
    assert!(!checkpoint.contains("Which environment?"));
    let mut restored: AcpDriver = serde_json::from_str(&checkpoint).unwrap();
    assert_eq!(restored, driver);
    let reply = restored
        .respond_elicitation(&form.request_id, accept(json!({"question_0":"Staging"})))
        .unwrap();
    assert_eq!(
        reply.frame,
        json!({"jsonrpc":"2.0","id":9,"result":{"action":"accept","content":{"question_0":"Staging"}}})
    );
    assert_eq!(
        restored
            .respond_elicitation(&form.request_id, AcpElicitationResponse::Decline)
            .unwrap_err(),
        AcpError::Elicitation
    );
    assert!(
        serde_json::to_value(&restored)
            .unwrap()
            .get("elicitations")
            .is_none()
    );
}

#[test]
fn blocking_forms_keep_declared_order_and_validate_answers_by_field_kind() {
    let mut driver = ready();
    driver.prompt().unwrap();
    // Raw bytes: building the frame through `Value` could reorder the keys.
    let line = br#"{"jsonrpc":"2.0","id":"form-1","method":"elicitation/create","params":{
        "sessionId":"s","mode":"form","message":"Deploy settings","_meta":{},
        "requestedSchema":{"type":"object","required":["zeta","count"],"properties":{
        "zeta":{"type":"string","minLength":2,"maxLength":10,"format":"email","description":"Your address"},
        "count":{"type":"integer","minimum":1,"maximum":5},
        "ratio":{"type":"number","minimum":0.5},
        "agree":{"type":"boolean","default":true},
        "legacy":{"type":"string","enum":["a","b"],"enumNames":["Option A","Option B"]},
        "tags":{"type":"array","items":{"anyOf":[{"const":"x","title":"X"},{"const":"y","title":"Y"}]}},
        "plain":{"type":"array","items":{"type":"string","enum":["p","q"]}}
    }}}}"#;
    let transition = driver.receive(line).unwrap();
    let [AcpFact::ElicitationRequested(form)] = transition.facts.as_slice() else {
        panic!("elicitation fact: {transition:?}")
    };
    assert!(!form.detached);
    let ids: Vec<_> = form.fields.iter().map(|f| f.id.as_str()).collect();
    assert_eq!(
        ids,
        ["zeta", "count", "ratio", "agree", "legacy", "tags", "plain"]
    );
    let kinds: Vec<_> = form.fields.iter().map(|f| f.kind.clone()).collect();
    assert_eq!(
        kinds[..4],
        [
            AcpFieldKind::Text {
                min_length: Some(2),
                max_length: Some(10)
            },
            AcpFieldKind::Number {
                integer: true,
                minimum: Some(1.into()),
                maximum: Some(5.into())
            },
            AcpFieldKind::Number {
                integer: false,
                minimum: serde_json::Number::from_f64(0.5),
                maximum: None
            },
            AcpFieldKind::Boolean,
        ]
    );
    assert_eq!(
        kinds[4],
        AcpFieldKind::Choice {
            options: vec![
                AcpChoice {
                    value: "a".into(),
                    label: Some("Option A".into())
                },
                AcpChoice {
                    value: "b".into(),
                    label: Some("Option B".into())
                },
            ],
            multiple: false
        }
    );
    assert!(
        matches!(&kinds[5], AcpFieldKind::Choice { multiple: true, options } if options[1].label.as_deref() == Some("Y"))
    );
    assert!(
        matches!(&kinds[6], AcpFieldKind::Choice { multiple: true, options } if options[0].label.is_none())
    );
    assert_eq!(form.fields[0].description.as_deref(), Some("Your address"));
    assert!(form.fields[0].required && form.fields[1].required && !form.fields[2].required);

    let id = form.request_id.clone();
    for (bad, field) in [
        (json!({"count":3}), "zeta"),
        (json!({"zeta":"me@x","count":3,"other":1}), "other"),
        (json!({"zeta":"m","count":3}), "zeta"),
        (json!({"zeta":"me@x","count":2.5}), "count"),
        (json!({"zeta":"me@x","count":9}), "count"),
        (json!({"zeta":"me@x","count":3,"ratio":0.1}), "ratio"),
        (json!({"zeta":"me@x","count":3,"agree":"yes"}), "agree"),
        (json!({"zeta":"me@x","count":3,"legacy":"c"}), "legacy"),
        (json!({"zeta":"me@x","count":3,"legacy":["a"]}), "legacy"),
        (json!({"zeta":"me@x","count":3,"tags":"x"}), "tags"),
        (json!({"zeta":"me@x","count":3,"tags":["x","x"]}), "tags"),
        (json!({"zeta":"me@x","count":3,"plain":["p","z"]}), "plain"),
    ] {
        assert_eq!(
            driver.respond_elicitation(&id, accept(bad)).unwrap_err(),
            AcpError::ElicitationField(field.into())
        );
    }
    let answer = json!({"zeta":"me@x","count":3,"ratio":0.75,"agree":false,"legacy":"b","tags":["y","x"],"plain":[]});
    let reply = driver
        .respond_elicitation(&id, accept(answer.clone()))
        .unwrap();
    assert_eq!(
        reply.frame,
        json!({"jsonrpc":"2.0","id":"form-1","result":{"action":"accept","content":answer}})
    );
    assert_eq!(reply.encode(&[]).unwrap(), bytes(reply.frame.clone()));

    let second = requested(
        &mut driver,
        json!(11),
        form_params(json!(null), codex_question_schema(true)),
    );
    assert!(second.fields.iter().all(|f| f.required));
    assert_eq!(
        driver
            .respond_elicitation(&second.request_id, AcpElicitationResponse::Decline)
            .unwrap()
            .frame,
        json!({"jsonrpc":"2.0","id":11,"result":{"action":"decline"}})
    );
}

#[test]
fn forms_outside_the_supported_subset_are_refused_with_invalid_params() {
    let mut driver = ready();
    driver.prompt().unwrap();
    let text = json!({"type":"string"});
    let schema = |properties: Value| json!({"type":"object","properties":properties});
    let many: serde_json::Map<_, _> = (0..=MAX_ELICITATION_FIELDS)
        .map(|i| (format!("f{i}"), text.clone()))
        .collect();
    let options: Vec<_> = (0..=MAX_ELICITATION_CHOICES)
        .map(|i| json!({"const":i.to_string(),"title":"t"}))
        .collect();
    let label = "l".repeat(MAX_ELICITATION_TEXT_BYTES);
    // Every field fits on its own, but the form as a whole does not.
    let wide: serde_json::Map<_, _> = (0..MAX_ELICITATION_FIELDS)
        .map(|i| {
            (
                format!("f{i}"),
                json!({"type":"string","title":label,"description":label}),
            )
        })
        .collect();
    let url = json!({"sessionId":"s","mode":"url","message":"Sign in","elicitationId":"e","url":"https://example.com"});
    let mut no_mode = simple_form();
    no_mode.as_object_mut().unwrap().remove("mode");
    let mut foreign = simple_form();
    foreign["sessionId"] = json!("other");
    let mut unknown_request = simple_form();
    unknown_request.as_object_mut().unwrap().remove("sessionId");
    unknown_request["requestId"] = json!(99);
    let mut long_message = simple_form();
    long_message["message"] = json!("m".repeat(MAX_ELICITATION_TEXT_BYTES + 1));
    let cases = [
        url,
        no_mode,
        foreign,
        unknown_request,
        long_message,
        form_params(
            json!(null),
            schema(json!({"nested":{"type":"object","properties":{}}})),
        ),
        form_params(json!(null), schema(json!({"when":{"type":"date"}}))),
        form_params(json!(null), schema(Value::Object(many))),
        form_params(json!(null), schema(Value::Object(wide))),
        form_params(
            json!(null),
            schema(json!({"pick":{"type":"string","oneOf":options}})),
        ),
        form_params(
            json!(null),
            schema(json!({"x".repeat(MAX_ELICITATION_FIELD_ID_BYTES + 1):text})),
        ),
        form_params(
            json!(null),
            json!({"type":"object","properties":{"a":text},"required":["b"]}),
        ),
        form_params(
            json!(null),
            schema(json!({"pick":{"type":"string","enum":["a","a"]}})),
        ),
    ];
    for (index, params) in cases.into_iter().enumerate() {
        let transition = driver.receive(&elicit(json!(index), params)).unwrap();
        assert!(transition.facts.is_empty(), "case {index}");
        let [reply] = transition.commands.as_slice() else {
            panic!("case {index}: {transition:?}")
        };
        assert_eq!(reply.frame["id"], index);
        assert_eq!(reply.frame["error"]["code"], -32602, "case {index}");
    }
    // A repeated property key would read differently on each side.
    let duplicate = br#"{"jsonrpc":"2.0","id":"dup","method":"elicitation/create","params":{"sessionId":"s","mode":"form","message":"m","requestedSchema":{"type":"object","properties":{"a":{"type":"string"},"a":{"type":"boolean"}}}}}"#;
    let transition = driver.receive(duplicate).unwrap();
    assert!(transition.facts.is_empty());
    assert_eq!(transition.commands[0].frame["error"]["code"], -32602);

    // A request-scoped form that names the running prompt is accepted.
    let prompt_id = 3;
    let mut scoped = simple_form();
    scoped.as_object_mut().unwrap().remove("sessionId");
    scoped["requestId"] = json!(prompt_id);
    requested(&mut driver, json!("scoped"), scoped.clone());
    // A live callback id cannot be reused.
    assert!(matches!(
        driver.receive(&elicit(json!("scoped"), scoped)),
        Err(AcpError::Frame(_))
    ));
}

#[test]
fn cancellation_and_prompt_end_answer_open_forms_and_interruption_drops_them() {
    // Cancelling the prompt cancels every open form.
    let mut driver = ready();
    let prompt = driver.prompt().unwrap();
    permission(&mut driver, json!(1));
    let async_form = form_params(
        json!({"codex":{"delivery":"async"}}),
        codex_question_schema(false),
    );
    requested(&mut driver, json!(2), async_form.clone());
    requested(&mut driver, json!("b"), simple_form());
    let step = driver.cancel().unwrap();
    let frames: Vec<_> = step.commands.iter().map(|c| c.frame.clone()).collect();
    assert_eq!(frames[0]["method"], "session/cancel");
    assert_eq!(
        frames[2..],
        [cancel_reply(json!(2)), cancel_reply(json!("b"))]
    );
    assert_eq!(
        step.facts,
        [
            AcpFact::PermissionExpired {
                request_id: AcpRequestId::Number(1)
            },
            AcpFact::ElicitationClosed {
                request_id: AcpRequestId::Number(2)
            },
            AcpFact::ElicitationClosed {
                request_id: AcpRequestId::String("b".into())
            },
        ]
    );
    // While the cancellation settles, a new form is cancelled on arrival.
    let late = driver.receive(&elicit(json!(4), simple_form())).unwrap();
    assert!(late.facts.is_empty());
    assert_eq!(late.commands[0].frame, cancel_reply(json!(4)));
    driver
        .receive(&response(&prompt, json!({"stopReason":"cancelled"})))
        .unwrap();

    // The end of the turn cancels open forms, detached or not, before the
    // turn's own fact.
    let prompt = driver.prompt().unwrap();
    requested(&mut driver, json!(5), async_form.clone());
    requested(&mut driver, json!(6), simple_form());
    let ended = driver
        .receive(&response(&prompt, json!({"stopReason":"end_turn"})))
        .unwrap();
    assert_eq!(
        ended
            .commands
            .iter()
            .map(|c| c.frame.clone())
            .collect::<Vec<_>>(),
        [cancel_reply(json!(5)), cancel_reply(json!(6))]
    );
    assert_eq!(
        ended.facts,
        [
            AcpFact::ElicitationClosed {
                request_id: AcpRequestId::Number(5)
            },
            AcpFact::ElicitationClosed {
                request_id: AcpRequestId::Number(6)
            },
            AcpFact::PromptEnded {
                stop_reason: "end_turn".into(),
                cancelled: false
            },
        ]
    );

    // Outside a prompt a form is cancelled on arrival.
    let idle = driver.receive(&elicit(json!(7), async_form)).unwrap();
    assert!(idle.facts.is_empty());
    assert_eq!(idle.commands[0].frame, cancel_reply(json!(7)));

    // A failed prompt also closes its forms.
    let prompt = driver.prompt().unwrap();
    requested(&mut driver, json!(8), simple_form());
    let failed = driver
        .receive(&bytes(json!({"jsonrpc":"2.0","id":prompt.frame["id"],"error":{"code":-32000,"message":"boom"}})))
        .unwrap();
    assert_eq!(failed.commands[0].frame, cancel_reply(json!(8)));
    assert!(matches!(
        failed.facts.as_slice(),
        [
            AcpFact::ElicitationClosed { .. },
            AcpFact::RequestFailed { .. }
        ]
    ));

    // Interruption has no transport: forms close without replies.
    driver.prompt().unwrap();
    requested(&mut driver, json!(9), simple_form());
    let interrupted = driver.interrupt();
    assert!(interrupted.commands.is_empty());
    assert_eq!(
        interrupted.facts,
        [
            AcpFact::ElicitationClosed {
                request_id: AcpRequestId::Number(9)
            },
            AcpFact::Interrupted {
                prompt_active: true
            },
        ]
    );
    assert_eq!(
        driver
            .respond_elicitation(&AcpRequestId::Number(9), AcpElicitationResponse::Cancel)
            .unwrap_err(),
        AcpError::Elicitation
    );
}

#[test]
fn open_forms_are_bounded() {
    let mut driver = ready();
    driver.prompt().unwrap();
    for id in 0..MAX_PENDING_ELICITATIONS {
        requested(&mut driver, json!(id), simple_form());
    }
    let overflow = driver
        .receive(&elicit(json!("over"), simple_form()))
        .unwrap();
    assert!(overflow.facts.is_empty());
    assert_eq!(overflow.commands[0].frame, cancel_reply(json!("over")));
}

#[test]
fn own_answer_boxes_name_their_question_by_each_agent_convention() {
    let mut driver = ready();
    driver.prompt().unwrap();
    // claude-agent-acp: a `<question>_custom` "Other" box per question, single
    // and multiple; one more box carries the JetBrains AIR marker instead.
    let form = requested(
        &mut driver,
        json!(10),
        form_params(
            json!(null),
            json!({"type":"object","properties":{
                "question_0":{"type":"string","title":"Pick","oneOf":[{"const":"A","title":"A"}]},
                "question_0_custom":{"type":"string","title":"Other"},
                "question_1":{"type":"array","title":"Several","items":{"anyOf":[{"const":"B","title":"B"}]}},
                "question_1_custom":{"type":"string","title":"Other"},
                "question_2":{"type":"string","title":"Tagged","oneOf":[{"const":"C","title":"C"}]},
                "box":{"type":"string","title":"Other",
                    "_meta":{"jetbrains":{"air":{"customAnswer":{"questionId":"question_2","isCustomAnswer":true}}}}},
                "plain":{"type":"string","title":"Not a companion"},
                "plain_custom":{"type":"string","title":"Its question is free text"}
            }}),
        ),
    );
    // `json!` sorts the properties; a frame's own order is covered above.
    let note_for = form
        .fields
        .iter()
        .map(|field| (field.id.as_str(), field.note_for.as_deref()))
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(
        note_for,
        std::collections::BTreeSet::from([
            ("question_0", None),
            ("question_0_custom", Some("question_0")),
            ("question_1", None),
            ("question_1_custom", Some("question_1")),
            ("question_2", None),
            ("box", Some("question_2")),
            ("plain", None),
            ("plain_custom", None),
        ])
    );
}
