use serde_json::{Value, json};

use super::*;

#[test]
fn a_command_wakes_its_machine_unless_told_otherwise() {
    let start = |more: Value| {
        let mut params = json!({"environmentId": "e", "commandId": "check-1", "argv": ["true"]});
        params
            .as_object_mut()
            .unwrap()
            .extend(more.as_object().unwrap().clone());
        serde_json::from_value::<EnvironmentCommandStartParams>(params)
    };
    let plain = start(json!({})).unwrap();
    assert_eq!(plain.secrets, None);
    assert!(plain.wake);
    assert_eq!(plain.wait_ms, 0);
    let none = start(json!({"secrets": "none", "wake": false})).unwrap();
    assert_eq!(
        none.secrets,
        Some(EnvironmentCommandSecrets::Set(
            EnvironmentCommandSecretSet::None
        ))
    );
    assert!(!none.wake);
    let named = start(json!({"secrets": ["LEDGER_PASSWORD"]})).unwrap();
    assert_eq!(
        named.secrets,
        Some(EnvironmentCommandSecrets::Names(vec![
            "LEDGER_PASSWORD".to_owned()
        ]))
    );
    for refused in [json!({"secrets": "some"}), json!({"secret": []})] {
        assert!(start(refused.clone()).is_err(), "{refused}");
    }
}

#[test]
fn removed_channels_have_no_api_or_bot_trigger() {
    for operation in crate::schema_export::full_method_manifest() {
        assert!(!operation.method.starts_with("channels/"));
        assert!(!operation.method.starts_with("deployment/channels/"));
    }
    assert!(
        serde_json::from_value::<BotTriggerSpec>(json!({
            "kind": "chat",
            "accountId": "example"
        }))
        .is_err()
    );
}

#[test]
fn session_retention_put_requires_an_explicit_nullable_policy() {
    assert!(
        serde_json::from_value::<SessionRetentionPutParams>(json!({
            "sessionId": "session_1"
        }))
        .is_err()
    );
    assert_eq!(
        serde_json::from_value::<SessionRetentionPutParams>(json!({
            "sessionId": "session_1",
            "deleteAfterCloseMs": null
        }))
        .expect("explicit null clears retention")
        .delete_after_close_ms,
        None
    );
}

#[test]
fn environment_agent_discovery_requires_resource_use_and_returns_public_descriptors() {
    assert_eq!(
        method_access(METHOD_ENVIRONMENTS_AGENTS_LIST),
        Some(MethodAccess::Universe(UniverseAction::UseResource)),
    );
    let response = EnvironmentAgentListResponse {
        agents: vec![EnvironmentAgentView {
            agent_id: "codex".into(),
            display_name: "Codex".into(),
            driver: "acp".into(),
        }],
        mcp_servers: vec![EnvironmentMcpServerView {
            name: "browser".into(),
            display_name: "Browser".into(),
        }],
    };
    assert_eq!(
        serde_json::to_value(response).unwrap(),
        json!({
            "agents": [{"agentId": "codex", "displayName": "Codex", "driver": "acp"}],
            "mcpServers": [{"name": "browser", "displayName": "Browser"}],
        }),
    );
    let without: EnvironmentAgentListResponse =
        serde_json::from_value(json!({"agents": []})).unwrap();
    assert!(without.mcp_servers.is_empty());
}

#[test]
fn session_start_retention_distinguishes_inherit_clear_and_override() {
    let decode = |value| {
        serde_json::from_value::<SessionStartParams>(value)
            .expect("valid session start")
            .delete_after_close_ms
    };
    assert_eq!(decode(json!({})), None);
    assert_eq!(decode(json!({ "deleteAfterCloseMs": null })), Some(None));
    assert_eq!(
        decode(json!({ "deleteAfterCloseMs": 86_400_000 })),
        Some(Some(86_400_000))
    );
}

#[test]
fn credential_create_params_redact_secret_in_debug_output() {
    let params: CredentialCreateParams = serde_json::from_value(json!({
        "vault": "6f9619ff-8b86-4011-b42d-00cf4fc964ff",
        "credentialId": "cred_1",
        "secret": "super-secret-token",
        "audience": "https://crm.example.com/mcp"
    }))
    .expect("deserialize create params");

    let debug = format!("{params:?}");

    assert!(!debug.contains("super-secret-token"), "{debug}");
    assert!(debug.contains("<redacted>"));
    assert_eq!(params.secret, "super-secret-token");
    assert_eq!(params.exposure, CredentialExposure::Brokered);
    assert_eq!(params.oauth, None);
}

#[test]
fn credential_create_params_with_a_token_set_redact_every_secret_in_debug_output() {
    let wire = json!({
        "vault": "6f9619ff-8b86-4011-b42d-00cf4fc964ff",
        "providerId": "mcp:crm",
        "exposure": "brokered",
        "secret": "super-secret-access-token",
        "audience": "https://crm.example.com/mcp",
        "oauth": {
            "kind": "mcp",
            "refreshToken": "super-secret-refresh-token",
            "tokenEndpoint": "https://as.example.com/token",
            "authorizationEndpoint": "https://as.example.com/authorize",
            "clientId": "client-1",
            "clientSecret": "super-secret-client-secret",
            "tokenEndpointAuthMethod": "clientSecretPost",
            "issuer": "https://as.example.com",
            "scopesSupported": ["crm.read"]
        }
    });
    let params: CredentialCreateParams =
        serde_json::from_value(wire.clone()).expect("deserialize token-set create params");

    let debug = format!("{params:?}");

    for secret in [
        "super-secret-access-token",
        "super-secret-refresh-token",
        "super-secret-client-secret",
    ] {
        assert!(!debug.contains(secret), "{debug}");
    }
    assert!(debug.contains("client-1"), "{debug}");
    let oauth = params.oauth.as_ref().expect("oauth settings");
    assert_eq!(oauth.kind, CredentialOAuthKind::Mcp);
    assert_eq!(
        oauth.refresh_token.as_deref(),
        Some("super-secret-refresh-token")
    );
    assert_eq!(
        oauth.token_endpoint_auth_method,
        Some(TokenEndpointAuthMethod::ClientSecretPost)
    );
    assert_eq!(serde_json::to_value(&params).expect("serialize"), wire);

    let minimal: CredentialOAuthSettings = serde_json::from_value(json!({
        "kind": "custom",
        "tokenEndpoint": "https://as.example.com/token",
        "authorizationEndpoint": "https://as.example.com/authorize",
        "clientId": "client-1"
    }))
    .expect("deserialize minimal oauth settings");
    assert_eq!(minimal.kind, CredentialOAuthKind::Custom);
    assert_eq!(minimal.refresh_token, None);
    assert_eq!(minimal.client_secret, None);
    assert_eq!(minimal.token_endpoint_auth_method, None);
    assert!(minimal.scopes_supported.is_empty());
}

#[test]
fn credential_lease_response_redacts_token_in_debug_output() {
    let response = CredentialLeaseResponse {
        token: "super-secret-leased-token".to_owned(),
        expires_at_ms: Some(1234),
        credential_id: "cred_1".to_owned(),
        provider_kind: CredentialProviderKind::StaticToken,
    };

    let debug = format!("{response:?}");

    assert!(!debug.contains("super-secret-leased-token"), "{debug}");
    assert!(debug.contains("<redacted>"));
    assert!(debug.contains("cred_1"));
}

#[test]
fn credential_provider_create_params_redact_secret_in_debug_output() {
    let params: CredentialProviderCreateParams = serde_json::from_value(json!({
        "vault": "6f9619ff-8b86-4011-b42d-00cf4fc964ff",
        "providerId": "lightspeed-github",
        "config": {"type": "githubApp", "appId": "12345"},
        "secret": "-----BEGIN RSA PRIVATE KEY-----\nsuper-secret-key"
    }))
    .expect("deserialize provider create params");

    let debug = format!("{params:?}");

    assert!(!debug.contains("super-secret-key"), "{debug}");
    assert!(debug.contains("<redacted>"));
    assert!(
        params
            .secret
            .as_deref()
            .unwrap()
            .contains("super-secret-key")
    );
}

#[test]
fn model_endpoint_headers_are_tagged_values_on_the_wire() {
    let endpoint = json!({
        "baseUrl": "https://router.example/v1",
        "headers": {
            "x-api-key": { "type": "credential", "credentialId": "cred_router" },
            "x-title": { "type": "literal", "value": "Lightspeed" },
        },
        "apiKinds": ["openai:completions"],
    });
    let decoded: ModelEndpointConfig =
        serde_json::from_value(endpoint.clone()).expect("deserialize endpoint");
    assert_eq!(
        decoded.headers.get("x-api-key"),
        Some(&RequestHeader::Credential {
            credential_id: "cred_router".to_owned(),
            vault: None,
        })
    );
    assert_eq!(
        decoded.headers.get("x-title"),
        Some(&RequestHeader::Literal {
            value: "Lightspeed".to_owned(),
        })
    );
    assert_eq!(serde_json::to_value(&decoded).unwrap(), endpoint);

    // A header is always tagged: a bare string names no value source.
    let bare = json!({
        "baseUrl": "https://router.example/v1",
        "headers": { "x-title": "Lightspeed" },
        "apiKinds": ["openai:completions"],
    });
    assert!(serde_json::from_value::<ModelEndpointConfig>(bare).is_err());

    // An endpoint without headers leaves the field out.
    let plain = ModelEndpointConfig {
        base_url: "https://router.example/v1".to_owned(),
        headers: Default::default(),
        api_kinds: vec!["openai:completions".to_owned()],
    };
    assert!(
        serde_json::to_value(&plain)
            .unwrap()
            .get("headers")
            .is_none()
    );
}

#[test]
fn mcp_servers_and_model_endpoints_share_one_header_shape() {
    let headers = json!({
        "x-tenant": { "type": "literal", "value": "acme" },
        "x-upstream-token": { "type": "credential", "credentialId": "cred_upstream" },
    });
    let expected = BTreeMap::from([
        (
            "x-tenant".to_owned(),
            RequestHeader::Literal {
                value: "acme".to_owned(),
            },
        ),
        (
            "x-upstream-token".to_owned(),
            RequestHeader::Credential {
                credential_id: "cred_upstream".to_owned(),
                vault: None,
            },
        ),
    ]);

    let server: McpServerInput = serde_json::from_value(json!({
        "serverId": "tracker",
        "serverUrl": "https://tracker.example/mcp",
        "defaultServerLabel": "tracker",
        "headers": headers,
    }))
    .expect("deserialize server");
    assert_eq!(server.headers, expected);
    assert_eq!(serde_json::to_value(&server).unwrap()["headers"], headers);

    let endpoint: ModelEndpointConfig = serde_json::from_value(json!({
        "baseUrl": "https://router.example/v1",
        "headers": headers,
        "apiKinds": ["openai:completions"],
    }))
    .expect("deserialize endpoint");
    assert_eq!(endpoint.headers, expected);
    assert_eq!(serde_json::to_value(&endpoint).unwrap()["headers"], headers);

    for name in ["api-key", "X-Api-Key", "Proxy-Authorization"] {
        assert!(is_credential_only_header(name), "{name}");
    }
    assert!(!is_credential_only_header("x-tenant"));
    assert!(
        CREDENTIAL_ONLY_HEADER_NAMES
            .windows(2)
            .all(|pair| pair[0] < pair[1])
    );

    // The value source is always named; nothing else is accepted.
    for invalid in [
        json!("acme"),
        json!({ "value": "acme" }),
        json!({ "type": "secret", "value": "acme" }),
        json!({ "type": "credential", "credential_id": "cred_upstream" }),
    ] {
        assert!(
            serde_json::from_value::<RequestHeader>(invalid.clone()).is_err(),
            "{invalid}"
        );
    }
}

#[test]
fn environment_provider_put_params_redact_credential_in_debug_output() {
    let params: DeploymentEnvironmentProviderPutParams = serde_json::from_value(json!({
        "providerId": "incus-local",
        "controllerEndpoint": "wss://incus.example.com/control",
        "credential": "provider-bearer-secret"
    }))
    .expect("deserialize environment provider put params");

    let debug = format!("{params:?}");

    assert!(!debug.contains("provider-bearer-secret"), "{debug}");
    assert!(debug.contains("<redacted>"));
    assert_eq!(params.credential.as_deref(), Some("provider-bearer-secret"));
}

#[test]
fn public_workflow_tool_input_rejects_runtime_builtin_definitions() {
    let input = json!({
        "name": "agent.start",
        "kind": { "type": "builtin", "settings": {} }
    });
    let error = serde_json::from_value::<WorkflowToolSpecInput>(input.clone())
        .expect_err("runtime-owned definitions are not public workflow declarations");
    assert_eq!(error.classify(), serde_json::error::Category::Data);
    let schema = serde_json::to_value(schemars::schema_for!(WorkflowToolSpecInput))
        .expect("workflow input schema");
    assert!(!jsonschema::is_valid(&schema, &input));
}

#[test]
fn integrated_session_creation_exposes_targets_and_completion_contracts() {
    let params: SessionStartParams = serde_json::from_value(json!({
        "sessionId": "session_1",
        "integration": {
            "version": 1,
            "lifecycleController": {
                "workflowId": "controller-1",
                "workflowKind": "order.workflow"
            },
            "tools": [{
                "definition": {
                    "workflowToolId": "accept-order",
                    "schemaRevision": 1,
                    "semanticType": "orders.accepted.v1",
                    "tool": {
                        "name": "accept_order",
                        "kind": {
                            "type": "function",
                            "inputSchemaRef": "sha256:input"
                        }
                    }
                },
                "target": {
                    "type": "bound",
                    "dispatch": "push",
                    "receiver": {
                        "workflowId": "receiver-1",
                        "workflowKind": "order.receiver"
                    }
                },
                "completion": {
                    "type": "promises",
                    "replySchemaRef": "sha256:reply",
                    "deadlineAfterMs": 30000,
                    "maxPromises": 4,
                    "keySource": {
                        "type": "arrayIndices",
                        "pointer": "/messages",
                        "prefix": "message-"
                    }
                }
            }]
        }
    }))
    .expect("integrated session params");

    let integration = params.integration.expect("integration");
    assert_eq!(integration.version, 1);
    assert_eq!(
        integration.tools[0].definition.tool.parallelism,
        ToolParallelismView::ParallelSafe
    );
    assert_eq!(
        serde_json::to_value(&integration).expect("serialize integration")["tools"][0]["definition"]
            ["tool"]["parallelism"],
        json!("parallelSafe")
    );
    assert!(matches!(
        integration.tools[0].target,
        WorkflowToolTargetInput::Bound {
            dispatch: BoundWorkflowToolDispatchInput::Push,
            ..
        }
    ));
    assert!(matches!(
        integration.tools[0].completion,
        WorkflowToolCompletionInput::Promises {
            key_source: WorkflowToolCompletionKeySourceInput::ArrayIndices { .. },
            ..
        }
    ));
}

#[test]
fn integrated_session_creation_rejects_receiver_shortcut_and_tool_targets() {
    for forbidden in ["receiver", "targetRequirement"] {
        let mut tool = json!({
            "definition": {
                "workflowToolId": "accept-order",
                "schemaRevision": 1,
                "semanticType": "orders.accepted.v1",
                "tool": {
                    "name": "accept_order",
                    "kind": {
                        "type": "function",
                        "inputSchemaRef": "sha256:input"
                    }
                }
            },
            "target": {
                "type": "bound",
                "dispatch": "pull",
                "receiver": {
                    "workflowId": "receiver-1",
                    "workflowKind": "order.receiver"
                }
            },
            "completion": {"type": "accepted"}
        });
        tool[forbidden] = json!({});
        let result = serde_json::from_value::<SessionStartParams>(json!({
            "integration": {"version": 1, "tools": [tool]}
        }));
        assert!(result.is_err(), "{forbidden} must not be accepted");
    }
}

#[test]
fn integrated_session_creation_rejects_bound_target_without_dispatch() {
    let result = serde_json::from_value::<SessionStartParams>(json!({
        "integration": {
            "version": 1,
            "tools": [{
                "definition": {
                    "workflowToolId": "accept-order",
                    "schemaRevision": 1,
                    "semanticType": "orders.accepted.v1",
                    "tool": {
                        "name": "accept_order",
                        "kind": {
                            "type": "function",
                            "inputSchemaRef": "sha256:input"
                        }
                    }
                },
                "target": {
                    "type": "bound",
                    "receiver": {
                        "workflowId": "receiver-1",
                        "workflowKind": "order.receiver"
                    }
                },
                "completion": {"type": "accepted"}
            }]
        }
    }));

    assert!(result.is_err(), "bound dispatch must be explicit");
}

#[test]
fn integrated_session_creation_decodes_joined_completion_with_or_without_a_deadline() {
    let params = serde_json::from_value::<SessionStartParams>(json!({
        "integration": {
            "version": 1,
            "tools": [{
                "definition": {
                    "workflowToolId": "send-message",
                    "schemaRevision": 1,
                    "semanticType": "plugin.receipt.v1",
                    "tool": {
                        "name": "message_send",
                        "kind": {"type": "function", "inputSchemaRef": "sha256:input"}
                    }
                },
                "target": {
                    "type": "bound",
                    "dispatch": "push",
                    "receiver": {
                        "workflowId": "plugin-1",
                        "workflowKind": "plugin.session"
                    }
                },
                "completion": {
                    "type": "joined",
                    "deadlineAfterMs": 30000
                }
            }]
        }
    }))
    .expect("Joined integrated session");
    assert!(matches!(
        params.integration.as_ref().expect("integration").tools[0].completion,
        WorkflowToolCompletionInput::Joined {
            deadline_after_ms: Some(30_000),
            ..
        }
    ));

    // The wire leaves it optional; admission requires it of a bound receiver.
    assert_eq!(
        serde_json::from_value::<WorkflowToolCompletionInput>(json!({
            "type": "joined"
        }))
        .expect("Joined without a deadline decodes"),
        WorkflowToolCompletionInput::Joined {
            reply_schema_ref: None,
            deadline_after_ms: None,
        }
    );
}

#[test]
fn run_terminal_notification_uses_token_only_wire_shape() {
    let params: RunStartParams = serde_json::from_value(json!({
        "sessionId": "session_1",
        "source": {"type": "input", "items": []},
        "notifyOnTerminal": {"token": "promise-1"}
    }))
    .expect("run terminal notification");
    assert_eq!(
        params.notify_on_terminal.expect("notification").token,
        "promise-1"
    );
    assert!(
        serde_json::from_value::<RunStartParams>(json!({
            "sessionId": "session_1",
            "source": {"type": "input", "items": []},
            "notifyOnTerminal": {
                "token": "promise-1",
                "holderWorkflowId": "caller-chosen-destination"
            }
        }))
        .is_err()
    );
}

#[test]
fn model_list_params_default_to_the_unfiltered_provider_list() {
    let params: ModelListParams = serde_json::from_value(json!({})).expect("params");
    assert!(!params.selectable_only);
    assert_eq!(
        serde_json::to_value(ModelListParams {
            selectable_only: true,
            ..ModelListParams::default()
        })
        .expect("serialize"),
        json!({ "selectableOnly": true })
    );
    let params: ModelListParams =
        serde_json::from_value(json!({ "operation": "decide" })).expect("params");
    assert_eq!(params.operation, Some(ModelOperation::Decide));
}

#[test]
fn mcp_server_put_params_default_approval_is_never_and_revision_optional() {
    let params: McpServerPutParams = serde_json::from_value(json!({
        "server": {
            "serverId": "echo",
            "serverUrl": "https://echo.example.com/mcp",
            "defaultServerLabel": "echo"
        }
    }))
    .expect("params");

    assert_eq!(params.server.approval, RemoteMcpApprovalPolicy::Never);
    assert_eq!(params.expected_revision, None);
    assert_eq!(params.server.credential, None);
}

#[test]
fn mcp_server_put_decodes_a_universe_credential() {
    let params: McpServerPutParams = serde_json::from_value(json!({
        "server": {
            "serverId": "echo",
            "serverUrl": "https://echo.example.com/mcp",
            "defaultServerLabel": "echo",
            "authPolicy": { "type": "requiredBearer" },
            "credential": { "type": "credential", "credentialId": "cred_1" }
        }
    }))
    .expect("params");

    assert_eq!(
        params.server.credential,
        Some(McpServerCredential::Credential {
            credential_id: "cred_1".to_owned(),
            vault: None,
        })
    );
}

#[test]
fn credential_references_name_their_vault_only_when_given() {
    let shared = McpServerCredential::Credential {
        credential_id: "tracker-token".to_owned(),
        vault: Some("research-shared".to_owned()),
    };
    let wire = json!({ "type": "credential", "credentialId": "tracker-token", "vault": "research-shared" });
    assert_eq!(serde_json::to_value(&shared).unwrap(), wire);
    assert_eq!(
        serde_json::from_value::<McpServerCredential>(wire).unwrap(),
        shared
    );

    let header = RequestHeader::Credential {
        credential_id: "tracker-token".to_owned(),
        vault: Some("research-shared".to_owned()),
    };
    let wire = json!({ "type": "credential", "credentialId": "tracker-token", "vault": "research-shared" });
    assert_eq!(serde_json::to_value(&header).unwrap(), wire);
    assert_eq!(
        serde_json::from_value::<RequestHeader>(wire).unwrap(),
        header
    );

    // Left out, the vault is resolved by the runtime and absent on the wire.
    let header = RequestHeader::Credential {
        credential_id: "tracker-token".to_owned(),
        vault: None,
    };
    assert_eq!(
        serde_json::to_value(&header).unwrap(),
        json!({ "type": "credential", "credentialId": "tracker-token" })
    );
}

#[test]
fn mcp_server_put_rejects_internal_transport_field() {
    let error = serde_json::from_value::<McpServerPutParams>(json!({
        "server": {
            "serverId": "echo",
            "serverUrl": "https://echo.example.com/mcp",
            "defaultServerLabel": "echo",
            "transport": "streamableHttp"
        }
    }))
    .expect_err("MCP transport is not public configuration");

    assert!(error.to_string().contains("unknown field `transport`"));
}

#[test]
fn session_event_serializes_with_cursor_and_kind() {
    let event = SessionEventView {
        cursor: EventCursor { seq: 3 },
        session_id: "session_1".to_owned(),
        observed_at_ms: 12,
        joins: EventJoinsView {
            run_id: Some("run_1".to_owned()),
            ..EventJoinsView::default()
        },
        kind: SessionEventKindView::RunCompleted {
            run_id: "run_1".to_owned(),
            output: Some(ContentRefView {
                blob_ref: "sha256:abc".to_owned(),
                mime: Some("text/plain".to_owned()),
                provider_kind: None,
                media_ref: None,
            }),
        },
    };

    let value = serde_json::to_value(event).expect("serialize session event");
    assert_eq!(
        value,
        json!({
            "cursor": {"seq":3}, "sessionId":"session_1", "observedAtMs":12,
            "joins":{"runId":"run_1"},
            "kind":{"type":"runCompleted","runId":"run_1","output":{"blobRef":"sha256:abc","mime":"text/plain","providerKind":null}}
        })
    );
}

#[test]
fn tool_batch_started_event_can_inline_tool_arguments() {
    let event = SessionEventView {
        cursor: EventCursor { seq: 4 },
        session_id: "session_1".to_owned(),
        observed_at_ms: 12,
        joins: EventJoinsView {
            run_id: Some("run_1".to_owned()),
            tool_batch_id: Some("tool_batch_1".to_owned()),
            ..EventJoinsView::default()
        },
        kind: SessionEventKindView::ToolBatchStarted {
            run_id: "run_1".to_owned(),
            turn_id: "turn_1".to_owned(),
            batch_id: "tool_batch_1".to_owned(),
            calls: vec![ToolCallEventView {
                tool_id: None,
                call_id: "call_1".to_owned(),
                tool_name: "read_file".to_owned(),
                arguments_ref: "sha256:args".to_owned(),
                arguments: Some(r#"{"path":"README.md"}"#.to_owned()),
                display: Some(ToolCallDisplayView {
                    group: ToolCallDisplayGroup::Explore,
                    verb: "Read".to_owned(),
                    target: Some("README.md".to_owned()),
                    detail: None,
                }),
            }],
        },
    };

    let value = serde_json::to_value(event).expect("serialize event");

    assert_eq!(
        value["kind"]["calls"][0],
        json!({
            "callId": "call_1",
            "toolName": "read_file",
            "argumentsRef": "sha256:args",
            "arguments": "{\"path\":\"README.md\"}",
            "display": {
                "group": "explore",
                "verb": "Read",
                "target": "README.md"
            }
        })
    );
}

#[test]
fn provider_context_entry_serializes_debug_metadata() {
    let entry = ContextEntryView {
        id: "item_42".to_owned(),
        key: None,
        kind: ContextEntryKindView::ProviderOpaque,
        content: crate::ContentRefView {
            blob_ref: "sha256:compact".to_owned(),
            mime: Some("application/json".to_owned()),
            provider_kind: Some("openai.responses.compaction".to_owned()),
            media_ref: None,
        },
        origin: None,
        provenance_ref: None,
        preview: Some("OpenAI Responses compaction item".to_owned()),
        provider_item_id: Some("item_compaction_1".to_owned()),
        token_estimate: Some(TokenEstimateView {
            tokens: 123,
            quality: TokenEstimateQualityView::ProviderCounted,
        }),
        text: None,
        text_truncated: false,
        display: None,
        citations: Vec::new(),
        source: None,
        supersedes: None,
        superseded_by: None,
    };

    let value = serde_json::to_value(entry).expect("serialize provider context entry");

    assert_eq!(
        value,
        json!({
            "id": "item_42",
            "kind": { "type": "providerOpaque" },
            "content": { "blobRef": "sha256:compact", "mime": "application/json", "providerKind": "openai.responses.compaction" },
            "preview": "OpenAI Responses compaction item",
            "providerItemId": "item_compaction_1",
            "tokenEstimate": {
                "tokens": 123,
                "quality": "providerCounted"
            }
        })
    );
}

#[test]
fn provider_context_entry_serializes_mcp_display() {
    let entry = ContextEntryView {
        id: "item_43".to_owned(),
        key: None,
        kind: ContextEntryKindView::ProviderOpaque,
        content: crate::ContentRefView {
            blob_ref: "sha256:mcp".to_owned(),
            mime: Some("application/json".to_owned()),
            provider_kind: Some("openai.responses.mcp_call".to_owned()),
            media_ref: None,
        },
        origin: None,
        provenance_ref: None,
        preview: Some("OpenAI Responses MCP tool call: echo.echo".to_owned()),
        provider_item_id: Some("mcp_1".to_owned()),
        token_estimate: None,
        text: None,
        text_truncated: false,
        display: Some(ProviderContextDisplayView {
            summary: ToolCallDisplayView {
                group: ToolCallDisplayGroup::Other,
                verb: "MCP".to_owned(),
                target: Some("echo.echo".to_owned()),
                detail: None,
            },
            tool_name: "echo.echo".to_owned(),
            status: ToolItemStatus::Succeeded,
            is_error: false,
            arguments: Some(r#"{"data":"simba"}"#.to_owned()),
            output: Some("Echoing your input: simba".to_owned()),
            error: None,
            duration_ms: None,
        }),
        citations: Vec::new(),
        source: None,
        supersedes: None,
        superseded_by: None,
    };

    let value = serde_json::to_value(entry).expect("serialize mcp provider context entry");

    assert_eq!(
        value,
        json!({
            "id": "item_43",
            "kind": { "type": "providerOpaque" },
            "content": { "blobRef": "sha256:mcp", "mime": "application/json", "providerKind": "openai.responses.mcp_call" },
            "preview": "OpenAI Responses MCP tool call: echo.echo",
            "providerItemId": "mcp_1",
            "display": {
                "summary": {
                    "group": "other",
                    "verb": "MCP",
                    "target": "echo.echo"
                },
                "toolName": "echo.echo",
                "status": "succeeded",
                "isError": false,
                "arguments": "{\"data\":\"simba\"}",
                "output": "Echoing your input: simba"
            }
        })
    );
}

#[test]
fn run_view_can_expose_tool_batches() {
    let run = RunView {
        output: None,
        output_text: None,
        id: "run_1".to_owned(),
        status: RunStatus::Running,
        started_at_ms: Some(10),
        finished_at_ms: None,
        source: RunViewSource::Input { items: Vec::new() },
        entries: Vec::new(),
        tool_batches: vec![ToolBatchView {
            id: "tool_batch_1".to_owned(),
            turn_id: "turn_1".to_owned(),
            status: ToolItemStatus::Succeeded,
            calls: vec![ToolCallView {
                tool_id: None,
                started_at_ms: None,
                finished_at_ms: None,
                duration_ms: None,
                media: Vec::new(),
                call_id: "call_1".to_owned(),
                tool_name: "read_file".to_owned(),
                arguments_ref: "sha256:args".to_owned(),
                arguments: Some(r#"{"path":"README.md"}"#.to_owned()),
                arguments_preview_truncated: false,
                output: Some("ok".to_owned()),
                output_ref: None,
                output_preview_truncated: false,
                output_bytes: None,
                truncated: false,
                is_error: false,
                status: ToolItemStatus::Succeeded,
                effects: Vec::new(),
                display: Some(ToolCallDisplayView {
                    group: ToolCallDisplayGroup::Explore,
                    verb: "Read".to_owned(),
                    target: Some("README.md".to_owned()),
                    detail: None,
                }),
            }],
        }],
        usage: None,
        pending_interactions: Vec::new(),
        failure: None,
        earlier_events_omitted: false,
        model_facts: None,
    };

    let value = serde_json::to_value(run).expect("serialize run");

    assert_eq!(value["startedAtMs"], 10);
    assert!(value.get("finishedAtMs").is_none());
    assert_eq!(
        value["toolBatches"][0],
        json!({
            "id": "tool_batch_1",
            "turnId": "turn_1",
            "status": "succeeded",
            "calls": [{
                "callId": "call_1",
                "toolName": "read_file",
                "argumentsRef": "sha256:args",
                "arguments": "{\"path\":\"README.md\"}",
                "output": "ok",
                "isError": false,
                "status": "succeeded",
                "display": {
                    "group": "explore",
                    "verb": "Read",
                    "target": "README.md"
                }
            }]
        })
    );
}

#[test]
fn a_workflow_tool_definition_keeps_its_namespace_apart_from_the_registry_id() {
    let definition = json!({
        "workflowToolId": "acme.review",
        "schemaRevision": 1,
        "semanticType": "acme.review.v1",
        "tool": {
            "name": "request_review",
            "kind": {"type": "function", "inputSchemaRef": "sha256:schema"},
        },
    });
    let input: WorkflowToolDefinitionInput =
        serde_json::from_value(definition.clone()).expect("definition");
    assert_eq!(input.workflow_tool_id, "acme.review");
    assert_eq!(input.tool.name, "request_review");

    let mut legacy = definition;
    legacy["toolId"] = legacy["workflowToolId"].take();
    legacy.as_object_mut().unwrap().remove("workflowToolId");
    assert!(serde_json::from_value::<WorkflowToolDefinitionInput>(legacy).is_err());
}

#[test]
fn session_lifecycle_status_serializes_as_string_enum() {
    assert_eq!(
        serde_json::to_value(SessionLifecycleStatus::New).expect("serialize status"),
        json!("new")
    );
}

#[test]
fn a_new_mcp_server_defaults_to_runtime_execution() {
    let input: McpServerInput = serde_json::from_value(json!({
        "serverId": "docs",
        "serverUrl": "https://docs.example.com/mcp",
        "defaultServerLabel": "docs",
    }))
    .expect("minimal server document");

    assert_eq!(input.execution, RemoteMcpExecution::Runtime);
    assert_eq!(
        serde_json::to_value(RemoteMcpExecution::Runtime).unwrap(),
        json!("runtime")
    );
}

#[test]
fn session_execution_failure_serializes_camel_case_and_is_omitted_when_absent() {
    for (failure, wire) in [
        (SessionExecutionFailureView::Failed, "failed"),
        (SessionExecutionFailureView::Terminated, "terminated"),
        (SessionExecutionFailureView::TimedOut, "timedOut"),
        (SessionExecutionFailureView::Missing, "missing"),
    ] {
        assert_eq!(
            serde_json::to_value(failure).expect("serialize"),
            json!(wire)
        );
    }
    let mut session = test_session("session_1".to_owned(), SessionLifecycleStatus::Open);
    let healthy = serde_json::to_value(&session).expect("serialize session");
    assert!(healthy.get("executionFailure").is_none());
    session.execution_failure = Some(SessionExecutionFailureView::TimedOut);
    let dead = serde_json::to_value(&session).expect("serialize session");
    assert_eq!(dead["lifecycleStatus"], json!("open"));
    assert_eq!(dead["activity"], json!("idle"));
    assert_eq!(dead["executionFailure"], json!("timedOut"));
}

#[test]
fn session_name_source_is_optional_and_read_only() {
    let mut session = test_session("session_1".into(), SessionLifecycleStatus::Open);
    session.display_name = Some("Review".into());
    let legacy = serde_json::to_value(&session).unwrap();
    assert!(legacy.get("displayNameSource").is_none());
    assert_eq!(
        serde_json::from_value::<SessionView>(legacy).unwrap(),
        session
    );
    for (source, wire) in [
        (DisplayNameSource::User, "user"),
        (DisplayNameSource::Agent, "agent"),
        (DisplayNameSource::System, "system"),
    ] {
        session.display_name_source = Some(source);
        let value = serde_json::to_value(&session).unwrap();
        assert_eq!(value["displayNameSource"], wire);
        assert_eq!(
            serde_json::from_value::<SessionView>(value).unwrap(),
            session
        );
    }
    let forged = json!({"sessionId":"session_1","displayName":"Review","displayNameSource":"user"});
    assert!(serde_json::from_value::<SessionStartParams>(forged.clone()).is_err());
    assert!(serde_json::from_value::<SessionRenameParams>(forged).is_err());
}

#[test]
fn session_view_exposes_the_external_launch_when_known() {
    let session = test_session("session_1".to_owned(), SessionLifecycleStatus::Open);
    let core = serde_json::to_value(&session).unwrap();
    assert_eq!(
        serde_json::from_value::<SessionView>(core).unwrap(),
        session
    );

    let external = SessionView {
        external: Some(ExternalSessionView {
            agent_id: "codex".to_owned(),
            environment_id: "environment_1".to_owned(),
            directory: Some("/work".to_owned()),
            options: Default::default(),
        }),
        ..session
    };
    let value = serde_json::to_value(&external).unwrap();
    assert_eq!(value["external"]["agentId"], "codex");
    assert_eq!(value["external"]["directory"], "/work");
    assert_eq!(
        serde_json::from_value::<SessionView>(value).unwrap(),
        external
    );
}

#[test]
fn run_lifecycle_statuses_keep_cancelling_distinct() {
    assert_eq!(
        serde_json::to_value(RunStatus::Cancelling).expect("serialize status"),
        json!("cancelling")
    );
}

#[test]
fn tool_call_status_can_represent_requested_calls() {
    assert_eq!(
        serde_json::to_value(ToolItemStatus::Requested).expect("serialize status"),
        json!("requested")
    );
    assert_eq!(
        serde_json::to_value(ToolItemStatus::Cancelled).expect("serialize status"),
        json!("cancelled")
    );
}

#[test]
fn session_id_validation_matches_public_api_shape() {
    assert_eq!(validate_session_id("session-1"), Ok(()));
    assert_eq!(validate_session_id("session_1.test:dev"), Ok(()));
    assert_eq!(validate_session_id(""), Err(SessionIdError::Empty));
    assert_eq!(
        validate_session_id("-session"),
        Err(SessionIdError::InvalidStart)
    );
    assert_eq!(
        validate_session_id("session/name"),
        Err(SessionIdError::InvalidCharacter { index: 7, ch: '/' })
    );
    assert_eq!(
        validate_session_id("session name"),
        Err(SessionIdError::InvalidCharacter { index: 7, ch: ' ' })
    );
}

#[test]
fn session_id_reserves_slash_as_the_workflow_id_separator() {
    // The hosted runtime composes Temporal workflow ids as
    // `{universe_id}/{session_id}`. Session ids rejecting
    // `/` is what makes that composition unambiguously splittable, so this is
    // a load-bearing invariant, not an incidental charset choice.
    assert_eq!(
        validate_session_id("universe/session"),
        Err(SessionIdError::InvalidCharacter { index: 8, ch: '/' })
    );
}

fn test_session(id: SessionId, lifecycle_status: SessionLifecycleStatus) -> SessionView {
    let retention = test_session_retention(&id);
    SessionView {
        external: None,
        supports_steering: true,
        execution_failure: None,
        access: test_access_summary(),
        activity: SessionActivity::Idle,
        metadata: Default::default(),
        id,
        display_name: Some("Test session".to_owned()),
        display_name_source: None,
        lifecycle_status,
        closed_at_ms: None,
        retention,
        active_run: None,
        pending_interactions: Vec::new(),
        lifecycle_controlled: false,
        config_revision: 0,
        profile: None,
        config: None,
        environment: None,
        start_model: None,
        config_status: None,
        active_config: None,
        created_at_ms: 1,
        updated_at_ms: 2,
        runs: Vec::new(),
        active_context: ContextView::default(),
        active_tools: ActiveToolsView::default(),
        integration: None,
        origin: None,
    }
}

fn test_session_retention(root_session_id: &str) -> SessionRetentionView {
    SessionRetentionView {
        root_session_id: root_session_id.to_owned(),
        delete_after_close_ms: None,
        delete_at_ms: None,
    }
}

fn test_registration_key() -> EnvironmentRegistrationKeyView {
    EnvironmentRegistrationKeyView {
        registration_key_id: "rk_harbor".to_owned(),
        display_name: "harbor".to_owned(),
        key_prefix: "lsrk_test-se".to_owned(),
        identity_mode: EnvironmentIdentityModeView::Ephemeral,
        max_active_environments: Some(8),
        ephemeral_disconnect_grace_ms: 300_000,
        offline_close_after_ms: None,
        declared_only: false,
        expires_at_ms: None,
        status: EnvironmentRegistrationKeyStatusView::Active,
        registered_environment_count: 1,
        active_environment_count: 1,
        last_registered_at_ms: Some(10),
        created_at_ms: 5,
        updated_at_ms: 5,
        revoked_at_ms: None,
    }
}

#[test]
fn registration_secret_views_redact_debug_output() {
    let response = EnvironmentRegistrationKeyCreateResponse {
        registration_key: test_registration_key(),
        secret: EnvironmentRegistrationSecretView("lsrk_plaintext".to_owned()),
    };
    let debug = format!("{response:?}");
    assert!(!debug.contains("lsrk_plaintext"));
    assert!(debug.contains("<redacted>"));
    let json = serde_json::to_value(&response).expect("serialize");
    assert_eq!(json["secret"], "lsrk_plaintext");
}

fn test_deployment_environment_provider(provider_id: &str) -> DeploymentEnvironmentProviderView {
    DeploymentEnvironmentProviderView {
        provider_id: provider_id.to_owned(),
        display_name: Some("Local Incus".to_owned()),
        controller_endpoint: "ws://127.0.0.1:19090/control".to_owned(),
        data_route_base: None,
        effective_data_route_base: Some("ws://127.0.0.1:19090/routes".to_owned()),
        has_credential: false,
        created_at_ms: 10,
        updated_at_ms: 20,
    }
}

#[test]
fn environment_provider_put_params_redact_credential_and_view_omits_it() {
    let params: DeploymentEnvironmentProviderPutParams = serde_json::from_value(json!({
        "providerId": "incus-local",
        "controllerEndpoint": "wss://provider.example/control",
        "credential": "provider-bearer-secret"
    }))
    .expect("put params");
    assert!(!params.clear_credential);
    assert!(params.data_route_base.is_none());
    assert!(!format!("{params:?}").contains("provider-bearer-secret"));
    let view = serde_json::to_value(test_deployment_environment_provider("incus-local"))
        .expect("serialize view");
    assert_eq!(view["hasCredential"], json!(false));
    assert!(view.get("credential").is_none());
    assert!(view.get("dataRouteBase").is_none());
    assert_eq!(
        view["effectiveDataRouteBase"],
        json!("ws://127.0.0.1:19090/routes")
    );
}

fn test_access_summary() -> ResourceAccessSummary {
    ResourceAccessSummary {
        visibility: Visibility::Universe,
        created_by: Some(Attribution::Local),
    }
}

#[test]
fn an_environment_variable_is_a_value_a_credential_or_a_provider_key() {
    let input = |source: Value| {
        serde_json::from_value::<EnvironmentVariableInput>(json!({ "source": source }))
    };
    for (wire, source) in [
        (
            json!({ "type": "value", "value": "eu-west-1" }),
            EnvironmentVariableSourceView::Value {
                value: "eu-west-1".to_owned(),
            },
        ),
        (
            json!({ "type": "credential", "credentialId": "cred_repo" }),
            EnvironmentVariableSourceView::Credential {
                credential_id: "cred_repo".to_owned(),
                vault: None,
            },
        ),
        (
            json!({ "type": "providerKey", "providerId": "model:openai" }),
            EnvironmentVariableSourceView::ProviderKey {
                provider_id: "model:openai".to_owned(),
                vault: None,
            },
        ),
        (
            json!({ "type": "credential", "credentialId": "cred_repo", "vault": "research-shared" }),
            EnvironmentVariableSourceView::Credential {
                credential_id: "cred_repo".to_owned(),
                vault: Some("research-shared".to_owned()),
            },
        ),
        (
            json!({ "type": "providerKey", "providerId": "model:openai", "vault": "research-shared" }),
            EnvironmentVariableSourceView::ProviderKey {
                provider_id: "model:openai".to_owned(),
                vault: Some("research-shared".to_owned()),
            },
        ),
    ] {
        assert_eq!(input(wire.clone()).expect("a source").source, source);
        assert_eq!(serde_json::to_value(&source).unwrap(), wire);
    }

    // A stored secret cannot be named: a bare secret id has no exposure to
    // check, so a request that carries one is refused.
    assert!(input(json!({ "type": "directSecret", "secretId": "authsec_1" })).is_err());

    // The published schema offers exactly the three sources.
    let mut generator = schemars::generate::SchemaSettings::draft07().into_generator();
    let schema = generator
        .root_schema_for::<EnvironmentVariableSourceView>()
        .to_value();
    let mut types: Vec<&str> = schema["oneOf"]
        .as_array()
        .expect("one schema per source")
        .iter()
        .filter_map(|variant| variant["properties"]["type"]["const"].as_str())
        .collect();
    types.sort_unstable();
    assert_eq!(types, ["credential", "providerKey", "value"]);
}

#[test]
fn gone_error_carries_the_permanent_universe_record() {
    let record = DeletedUniverseView {
        metadata: Default::default(),
        universe_id: "universe".into(),
        handle: "old".into(),
        display_name: None,
        created_at_ms: 1,
        deleting_at_ms: 2,
        deleted_at_ms: 3,
        requested_by: Attribution::Local,
        summary: json!({"contained":{"sessions":2},"removed":{"workflowsTerminated":1}}),
    };
    let error = AgentApiError::gone(record.clone());
    assert_eq!(error.kind, AgentApiErrorKind::Gone);
    let value = serde_json::to_value(&error).unwrap();
    assert_eq!(value["kind"], "gone");
    assert_eq!(value["deletedUniverse"]["handle"], "old");
    let decoded: AgentApiError = serde_json::from_value(value).unwrap();
    assert_eq!(decoded.deleted_universe.as_deref(), Some(&record));
}

#[test]
fn external_session_content_and_supervision_use_the_shared_wire_shapes() {
    let entries: Vec<ContextEntryView> = serde_json::from_value(json!([{
        "id": "ls-1-4-call",
        "kind": {"type": "toolCall", "callId": "ls-1-4-call", "name": "Run tests"},
        "content": {"blobRef": "sha256:args", "mime": "text/plain", "providerKind": null},
        "source": {"type": "externalAgent", "runId": "run_2"},
        "display": {
            "summary": {"group": "execute", "verb": "Run", "target": "cargo test"},
            "toolName": "Run tests", "status": "running"
        }
    }]))
    .unwrap();
    let committed = serde_json::to_value(SessionEventKindView::ExternalEntriesCommitted {
        entries: entries.clone(),
    })
    .unwrap();
    assert_eq!(committed["type"], "externalEntriesCommitted");
    assert_eq!(committed["entries"][0]["source"]["type"], "externalAgent");
    assert!(
        committed["entries"][0]["display"]
            .get("durationMs")
            .is_none()
    );

    let lost = serde_json::to_value(SessionEventKindView::ExternalAgentDiagnostic {
        instance_id: "ls-1".into(),
        diagnostic: ExternalAgentDiagnosticView::InstanceLost {
            reason: "exited".into(),
        },
    })
    .unwrap();
    assert_eq!(
        lost,
        json!({"type": "externalAgentDiagnostic", "instanceId": "ls-1",
               "diagnostic": {"type": "instanceLost", "reason": "exited"}})
    );
    assert_eq!(
        serde_json::to_value(RunFailureKindView::ConversationLost).unwrap(),
        "conversationLost"
    );
}

#[test]
fn provider_bindable_is_left_to_the_vault_default_unless_given() {
    let config = json!({ "type": "modelApiKey" });
    let create: CredentialProviderCreateParams = serde_json::from_value(
        json!({ "vault": "shared", "providerId": "openai", "config": config }),
    )
    .unwrap();
    assert_eq!(create.bindable, None);
    assert!(
        serde_json::to_value(&create)
            .unwrap()
            .get("bindable")
            .is_none()
    );

    let put: CredentialProviderPutParams = serde_json::from_value(json!({
        "vault": "shared",
        "providerId": "openai",
        "config": config,
        "bindable": true,
        "secret": "sk-secret",
    }))
    .unwrap();
    assert_eq!(put.bindable, Some(true));
    let debug = format!("{put:?}");
    assert!(debug.contains("bindable: Some(true)"));
    assert!(!debug.contains("sk-secret"));
}

#[test]
fn a_listed_model_provider_names_the_kind_and_id_of_its_vault() {
    let view = ModelProviderDiscoveryView {
        provider_id: "openai".to_owned(),
        api_kinds: vec!["openai:responses".to_owned()],
        fetched_at_ms: None,
        error: None,
        credential: ModelProviderCredentialStatus::Configured,
        credential_source: ModelProviderCredentialSource::Vault,
        vault: Some("7b0c3c1e-0000-4000-8000-000000000001".to_owned()),
    };
    let wire = serde_json::to_value(&view).unwrap();
    assert_eq!(wire["credentialSource"], "vault");
    assert_eq!(wire["vault"], "7b0c3c1e-0000-4000-8000-000000000001");

    // The deployment-wide key fallback is gone from the vocabulary.
    assert!(serde_json::from_value::<ModelProviderCredentialSource>(json!("deployment")).is_err());
}

#[test]
fn a_new_universe_may_start_with_shared_vaults() {
    let params: DeploymentUniverseCreateParams = serde_json::from_value(json!({
        "universeId": "7b0c3c1e-0000-4000-8000-000000000002",
        "vaults": ["research-shared", "org-default"],
    }))
    .unwrap();
    assert_eq!(params.vaults, ["research-shared", "org-default"]);

    let bare: DeploymentUniverseCreateParams = serde_json::from_value(json!({
        "universeId": "7b0c3c1e-0000-4000-8000-000000000002",
    }))
    .unwrap();
    assert!(bare.vaults.is_empty());
    assert!(serde_json::to_value(&bare).unwrap().get("vaults").is_none());
}

/// The complete example of the manual: every setting once.
fn full_profile() -> Value {
    json!({
        "profileId": "coder",
        "displayName": "Coder",
        "description": "Writes and tests code in the shop repository.",
        "instructions": "Write and test code. Keep changes small.",
        "model": {
            "providerId": "openai",
            "apiKind": "openai:responses",
            "model": "gpt-6-astra",
            "options": {
                "reasoningEffort": "high",
                "maxOutputTokens": 32000,
                "processingTier": "fast",
                "parallelToolUse": true,
                "inputLimitTokens": 400000,
                "compaction": {
                    "mode": "providerStandalone",
                    "compactThresholdTokens": 300000,
                    "targetTokens": 60000
                }
            }
        },
        "environmentUse": {
            "access": "exec",
            "instructions": true,
            "skills": true,
            "mcpServers": true
        },
        "mcpServers": ["github", "wiki-read"],
        "agents": {
            "profiles": ["reviewer"],
            "installed": "all",
            "reach": "all",
            "configure": true,
            "configureSelf": true,
            "maxDepth": 2,
            "maxConcurrent": 4,
            "runTimeoutMs": 1800000
        },
        "universe": {
            "environments": ["build"],
            "mcpServers": "all",
            "workspaces": "all"
        },
        "tools": {
            "webFetch": true,
            "webSearch": { "allowedDomains": ["docs.example.com"] },
            "timers": true,
            "codeMode": { "timeoutMs": 60000, "maxToolCalls": 128 }
        },
        "environment": { "environmentId": "build", "directory": "shop" },
        "metadata": { "team": "shop" },
        "lifecycle": { "deleteAfterCloseMs": 2592000000_u64 }
    })
}

#[test]
fn a_profile_keeps_exactly_what_was_written() {
    let profile: AgentProfileInput = serde_json::from_value(full_profile()).unwrap();
    assert_eq!(serde_json::to_value(profile).unwrap(), full_profile());

    let small = json!({
        "profileId": "notes",
        "workspaces": {
            "attached": [{ "path": "/notes", "workspaceId": "notes", "access": "edit" }],
            "skills": true
        }
    });
    let profile: AgentProfileInput = serde_json::from_value(small.clone()).unwrap();
    assert_eq!(serde_json::to_value(profile).unwrap(), small);
}

#[test]
fn a_profile_refuses_settings_that_it_does_not_know() {
    for (path, value) in [
        ("", json!({ "config": { "features": {} } })),
        ("", json!({ "vfs": {} })),
        ("", json!({ "retention": { "deleteAfterCloseMs": 1 } })),
        (
            "/model/options",
            json!({ "toolChoice": { "type": "auto" } }),
        ),
        ("/environmentUse", json!({ "agents": true })),
        ("/agents", json!({ "agents": [] })),
        ("/universe", json!({ "profiles": "all" })),
        ("/environment", json!({ "access": "exec" })),
        ("/tools", json!({ "shell": true })),
        ("/tools/codeMode", json!({ "allowedTools": [] })),
        ("/lifecycle", json!({ "closeAfterIdleMs": 1 })),
    ] {
        let mut profile = full_profile();
        let target = profile.pointer_mut(path).unwrap().as_object_mut().unwrap();
        let (name, value) = value.as_object().unwrap().iter().next().unwrap();
        target.insert(name.clone(), value.clone());
        let error = serde_json::from_value::<AgentProfileInput>(profile).unwrap_err();
        assert!(
            error
                .to_string()
                .contains(&format!("unknown field `{name}`")),
            "{path}/{name}: {error}"
        );
    }
}

#[test]
fn choosing_an_environment_needs_an_answer_and_null_removes_the_choice() {
    let parse = |value: Value| serde_json::from_value::<SessionEnvironmentPutParams>(value);
    assert!(parse(json!({ "sessionId": "session_1" })).is_err());
    let cleared = parse(json!({ "sessionId": "session_1", "environment": null })).unwrap();
    assert_eq!(cleared.environment, None);
    let chosen = json!({ "sessionId": "session_1", "environment": { "directory": "work" } });
    assert_eq!(
        parse(chosen)
            .unwrap()
            .environment
            .unwrap()
            .directory
            .as_deref(),
        Some("work")
    );
}

#[test]
fn a_new_configuration_can_keep_remove_or_replace_the_environment() {
    let parse = |mut value: Value| {
        value["sessionId"] = json!("session_1");
        value["config"] = json!({});
        serde_json::from_value::<SessionConfigPutParams>(value)
            .unwrap()
            .environment
    };
    assert_eq!(parse(json!({})), None);
    assert_eq!(parse(json!({ "environment": null })), Some(None));
    let chosen = parse(json!({ "environment": { "environmentId": "staging" } }));
    assert_eq!(
        chosen.flatten().unwrap().environment_id.as_deref(),
        Some("staging")
    );
}
