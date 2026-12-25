use api::BlobPutItem;
use harness::ToolName;

use super::*;
use tools::prompts::active_prompt_instruction_entries as active_prompt_context_entries;
use tools::skills::SkillLocation;
use vfs::VfsPath;

#[tokio::test]
async fn summaries_follow_name_writes_without_inheriting_creator_or_branch_source() {
    use harness::storage::{
        CreateClonedSession, CreateForkedSession, CreateSession, DisplayNameSource as Source,
        InMemorySessionStore,
    };
    let store = InMemorySessionStore::new();
    let id = SessionId::new("review");
    let parent = store
        .create_session(CreateSession {
            session_id: id.clone(),
            display_name: Some("Review".into()),
            display_name_source: Some(Source::System),
            metadata: Default::default(),
            origin: None,
            created_at_ms: 1,
            delete_after_close_ms: None,
        })
        .await
        .unwrap();
    let summary = |record: harness::storage::SessionRecord| {
        session_summary_view(
            record.clone(),
            &record,
            ResourceAccessSummary {
                visibility: Visibility::Universe,
                created_by: Some(Attribution::Actor { id: "alice".into() }),
            },
        )
    };
    let initial = summary(parent);
    assert_eq!(
        initial.display_name_source,
        Some(api::DisplayNameSource::System)
    );
    let renamed = summary(
        store
            .set_session_display_name(&id, initial.display_name.clone(), Some(Source::User))
            .await
            .unwrap(),
    );
    assert_eq!(renamed.display_name, initial.display_name);
    assert_eq!(
        renamed.display_name_source,
        Some(api::DisplayNameSource::User)
    );
    assert!(renamed.revision > initial.revision);

    let cloned = store
        .create_cloned_session(CreateClonedSession {
            source_session_id: id.clone(),
            session_id: SessionId::new("clone"),
            created_at_ms: 2,
            opening_events: vec![],
        })
        .await
        .unwrap();
    let forked = store
        .create_forked_session(CreateForkedSession {
            source_session_id: id.clone(),
            session_id: SessionId::new("fork"),
            created_at_ms: 2,
            source_seq: harness::EventSeq::new(0),
        })
        .await
        .unwrap();
    let cleared = store
        .set_session_display_name(&id, None, None)
        .await
        .unwrap();
    for record in [cloned, forked, cleared] {
        let view = summary(record);
        assert_eq!(view.display_name, None);
        assert_eq!(view.display_name_source, None);
    }
}

fn active_entry(kind: ContextEntryKind) -> harness::ContextEntry {
    harness::ContextEntry {
        origin: Some("user:ada".to_owned()),
        entry_id: harness::ContextEntryId::new(3),
        key: None,
        kind,
        source: harness::ContextEntrySource::RunInput {
            run_id: harness::RunId::new(1),
            input_index: 0,
        },
        content: harness::ContentRef::text(BlobRef::from_bytes(b"original")),
        preview: None,
        provenance_ref: None,
        token_estimate: Some(harness::TokenEstimate {
            tokens: 900,
            quality: harness::TokenEstimateQuality::ProviderCounted,
        }),
        supersedes: None,
    }
}

fn text_item(text: &str) -> InputItem {
    InputItem::Text {
        origin: None,
        provenance_ref: None,
        text: text.to_owned(),
    }
}

#[test]
fn replacements_keep_the_entry_kind_and_origin() {
    let tool_result = ContextEntryKind::ToolResult {
        call_id: harness::ToolCallId::try_new("call_1").expect("call id"),
        is_error: false,
    };
    let active = active_entry(tool_result.clone());
    let item = text_item("[tool result removed by operator]");
    let input = replacement_input(
        &active,
        input::user_message_input(BlobRef::from_bytes(b"placeholder")),
        &item,
    )
    .expect("tool result takes text");
    assert_eq!(input.kind, tool_result);
    assert_eq!(input.origin.as_deref(), Some("user:ada"));
    assert_eq!(
        input.token_estimate,
        Some(harness::TokenEstimate {
            tokens: 9,
            quality: harness::TokenEstimateQuality::Estimated,
        })
    );

    let media = InputItem::Media {
        origin: None,
        blob_ref: BlobRef::from_bytes(b"png").as_str().to_owned(),
        mime: "image/png".to_owned(),
        kind: api::MediaKind::Image,
        name: None,
    };
    let failure = replacement_input(
        &active,
        input::user_message_input(BlobRef::from_bytes(b"png")),
        &media,
    )
    .expect_err("tool result refuses media");
    assert_eq!(failure.kind, InputAdmissionFailureKind::AdmissionRejected);

    let assistant = active_entry(ContextEntryKind::Message {
        role: ContextMessageRole::Assistant,
    });
    let failure = replacement_input(
        &assistant,
        input::user_message_input(BlobRef::from_bytes(b"x")),
        &item,
    )
    .expect_err("assistant output is not replaceable");
    assert_eq!(failure.kind, InputAdmissionFailureKind::AdmissionRejected);
}

#[test]
fn admission_failure_mapping_uses_gateway_error_kinds() {
    assert_eq!(
        failure(AgentAdmissionFailureKind::RejectedCommand)
            .api_error()
            .kind,
        AgentApiErrorKind::Rejected
    );
    let with_rejection = |rejection| AgentAdmissionFailure {
        rejection: Some(rejection),
        ..failure(AgentAdmissionFailureKind::RejectedCommand)
    };
    use harness::CommandRejectionKind as Kind;
    assert_eq!(
        with_rejection(harness::CommandRejection::context_revision_conflict(1, 2))
            .api_error()
            .kind,
        AgentApiErrorKind::Conflict
    );
    for (kind, expected) in [
        (Kind::Invalid, AgentApiErrorKind::InvalidRequest),
        (
            Kind::ProviderCompatibility,
            AgentApiErrorKind::InvalidRequest,
        ),
        (Kind::RevisionConflict, AgentApiErrorKind::Conflict),
        (Kind::Conflict, AgentApiErrorKind::Conflict),
        (Kind::Internal, AgentApiErrorKind::Internal),
        (Kind::ActiveWork, AgentApiErrorKind::Rejected),
        (Kind::SessionLifecycle, AgentApiErrorKind::Rejected),
        (Kind::Refused, AgentApiErrorKind::Rejected),
        (
            Kind::InputTypeUnsupported,
            AgentApiErrorKind::InputTypeUnsupported,
        ),
    ] {
        let error = with_rejection(harness::CommandRejection::new(kind, "the reason")).api_error();
        assert_eq!(error.kind, expected);
        assert_eq!(error.message, "the reason");
    }
}

#[test]
fn declared_workflow_tools_api_maps_bound_promise_function_tools() {
    let input_schema_ref = BlobRef::from_bytes(br#"{"type":"object"}"#);
    let reply_schema_ref = BlobRef::from_bytes(br#"{"type":"string"}"#);
    let declaration = declared_workflow_tools_from_api(SessionIntegrationInput {
        version: 1,
        lifecycle_controller: Some(WorkflowEndpointInput {
            workflow_id: "controller-1".to_owned(),
            workflow_kind: "order.workflow".to_owned(),
        }),
        tools: vec![WorkflowToolDeclarationInput {
            definition: WorkflowToolDefinitionInput {
                workflow_tool_id: "accept-order".to_owned(),
                schema_revision: 2,
                semantic_type: "orders.accepted.v1".to_owned(),
                tool: WorkflowToolSpecInput {
                    name: "accept_order".to_owned(),
                    kind: WorkflowToolKindInput::Function {
                        description_ref: None,
                        input_schema_ref: input_schema_ref.as_str().to_owned(),
                        output_schema_ref: None,
                        strict: Some(true),
                        provider_options_ref: None,
                    },
                    parallelism: ToolParallelismView::ParallelSafe,
                },
            },
            target: WorkflowToolTargetInput::Bound {
                receiver: WorkflowEndpointInput {
                    workflow_id: "receiver-1".to_owned(),
                    workflow_kind: "order.receiver".to_owned(),
                },
                dispatch: BoundWorkflowToolDispatchInput::Push,
            },
            completion: WorkflowToolCompletionInput::Promises {
                reply_schema_ref: Some(reply_schema_ref.as_str().to_owned()),
                deadline_after_ms: Some(30_000),
                max_promises: 4,
                key_source: WorkflowToolCompletionKeySourceInput::ArrayIndices {
                    pointer: "/orders".to_owned(),
                    prefix: "order-".to_owned(),
                },
            },
        }],
    })
    .expect("map declared workflow tools");

    assert_eq!(
        declaration.lifecycle_controller,
        Some(WorkflowEndpointRef {
            workflow_id: "controller-1".to_owned(),
            workflow_kind: "order.workflow".to_owned(),
        })
    );
    let tool = &declaration.tools[0];
    assert_eq!(
        tool.completion,
        WorkflowToolCompletion::Promises {
            reply_schema_ref: Some(reply_schema_ref),
            deadline_after_ms: Some(30_000),
            max_promises: 4,
            key_source: WorkflowToolCompletionKeySource::ArrayIndices {
                pointer: "/orders".to_owned(),
                prefix: "order-".to_owned(),
            },
        }
    );
    assert_eq!(
        tool.target,
        WorkflowToolTarget::Bound {
            receiver: WorkflowEndpointRef {
                workflow_id: "receiver-1".to_owned(),
                workflow_kind: "order.receiver".to_owned(),
            },
            dispatch: BoundWorkflowToolDispatch::Push,
        }
    );
    assert_eq!(tool.definition.tool.id.as_str(), "accept_order");
    let ToolKind::Function(function) = &tool.definition.tool.kind else {
        panic!("API workflow tool must map to a function tool");
    };
    assert_eq!(function.input_schema_ref, input_schema_ref);
    assert_eq!(function.strict, Some(true));
}

#[test]
fn declared_workflow_tools_api_maps_bound_accepted_function_tools() {
    let input_schema_ref = BlobRef::from_bytes(br#"{"type":"object"}"#);
    let declaration = declared_workflow_tools_from_api(SessionIntegrationInput {
        version: 1,
        lifecycle_controller: None,
        tools: vec![WorkflowToolDeclarationInput {
            definition: WorkflowToolDefinitionInput {
                workflow_tool_id: "channel-noop".to_owned(),
                schema_revision: 1,
                semantic_type: "plugin.noop.v1".to_owned(),
                tool: WorkflowToolSpecInput {
                    name: "channel_noop".to_owned(),
                    kind: WorkflowToolKindInput::Function {
                        description_ref: None,
                        input_schema_ref: input_schema_ref.as_str().to_owned(),
                        output_schema_ref: None,
                        strict: Some(true),
                        provider_options_ref: None,
                    },
                    parallelism: ToolParallelismView::ParallelSafe,
                },
            },
            target: WorkflowToolTargetInput::Bound {
                receiver: WorkflowEndpointInput {
                    workflow_id: "plugins/session-1".to_owned(),
                    workflow_kind: "plugin.session".to_owned(),
                },
                dispatch: BoundWorkflowToolDispatchInput::Push,
            },
            completion: WorkflowToolCompletionInput::Accepted,
        }],
    })
    .expect("map Accepted workflow tool");

    assert_eq!(
        declaration.tools[0].completion,
        WorkflowToolCompletion::Accepted
    );
    assert_eq!(
        declaration.tools[0].target,
        WorkflowToolTarget::Bound {
            receiver: WorkflowEndpointRef {
                workflow_id: "plugins/session-1".to_owned(),
                workflow_kind: "plugin.session".to_owned(),
            },
            dispatch: BoundWorkflowToolDispatch::Push,
        }
    );
}

#[test]
fn declared_workflow_tools_api_maps_joined_completion() {
    let input_schema_ref = BlobRef::from_bytes(br#"{"type":"object"}"#);
    let reply_schema_ref = BlobRef::from_bytes(br#"{"type":"object"}"#);
    let declaration = declared_workflow_tools_from_api(SessionIntegrationInput {
        version: 1,
        lifecycle_controller: None,
        tools: vec![WorkflowToolDeclarationInput {
            definition: WorkflowToolDefinitionInput {
                workflow_tool_id: "message-send".to_owned(),
                schema_revision: 1,
                semantic_type: "plugin.receipt.v1".to_owned(),
                tool: WorkflowToolSpecInput {
                    name: "message_send".to_owned(),
                    kind: WorkflowToolKindInput::Function {
                        description_ref: None,
                        input_schema_ref: input_schema_ref.as_str().to_owned(),
                        output_schema_ref: None,
                        strict: Some(true),
                        provider_options_ref: None,
                    },
                    parallelism: ToolParallelismView::ParallelSafe,
                },
            },
            target: WorkflowToolTargetInput::Bound {
                receiver: WorkflowEndpointInput {
                    workflow_id: "plugins/session-1".to_owned(),
                    workflow_kind: "plugin.session".to_owned(),
                },
                dispatch: BoundWorkflowToolDispatchInput::Push,
            },
            completion: WorkflowToolCompletionInput::Joined {
                reply_schema_ref: Some(reply_schema_ref.as_str().to_owned()),
                deadline_after_ms: Some(30_000),
            },
        }],
    })
    .expect("map Joined workflow tool");

    assert_eq!(
        declaration.tools[0].completion,
        WorkflowToolCompletion::Joined {
            reply_schema_ref: Some(reply_schema_ref),
            deadline_after_ms: Some(30_000),
        }
    );
}

#[test]
fn declared_workflow_tools_api_maps_start_targets_and_reply_completion() {
    let input_schema_ref = BlobRef::from_bytes(br#"{"type":"object"}"#);
    let recipe_bytes = br#"{"workflowType":"PluginSendWorkflow","taskQueue":"plugin"}"#;
    let recipe_ref = BlobRef::from_bytes(recipe_bytes);
    let recipe_fingerprint = temporal_workflow::workflow_tool_recipe_fingerprint(recipe_bytes);
    let declaration = declared_workflow_tools_from_api(SessionIntegrationInput {
        version: 1,
        lifecycle_controller: None,
        tools: vec![WorkflowToolDeclarationInput {
            definition: WorkflowToolDefinitionInput {
                workflow_tool_id: "channel-send".to_owned(),
                schema_revision: 1,
                semantic_type: "plugin.send.v1".to_owned(),
                tool: WorkflowToolSpecInput {
                    name: "channel_send".to_owned(),
                    kind: WorkflowToolKindInput::Function {
                        description_ref: None,
                        input_schema_ref: input_schema_ref.as_str().to_owned(),
                        output_schema_ref: None,
                        strict: Some(true),
                        provider_options_ref: None,
                    },
                    parallelism: ToolParallelismView::Exclusive,
                },
            },
            target: WorkflowToolTargetInput::Start {
                start: WorkflowStartRefInput {
                    recipe_format: temporal_workflow::WORKFLOW_TOOL_RECIPE_FORMAT_V1,
                    recipe_revision: 3,
                    recipe_ref: recipe_ref.as_str().to_owned(),
                    recipe_fingerprint: recipe_fingerprint.clone(),
                },
            },
            completion: WorkflowToolCompletionInput::Promises {
                reply_schema_ref: None,
                deadline_after_ms: Some(60_000),
                max_promises: 1,
                key_source: WorkflowToolCompletionKeySourceInput::Reply,
            },
        }],
    })
    .expect("map start workflow tool");

    let tool = &declaration.tools[0];
    assert_eq!(
        tool.target,
        WorkflowToolTarget::Start {
            start: WorkflowStartRef {
                recipe_format: temporal_workflow::WORKFLOW_TOOL_RECIPE_FORMAT_V1,
                recipe_revision: 3,
                recipe_ref,
                recipe_fingerprint,
            }
        }
    );
    assert!(matches!(
        tool.completion,
        WorkflowToolCompletion::Promises {
            max_promises: 1,
            key_source: WorkflowToolCompletionKeySource::Reply,
            ..
        }
    ));
}

#[test]
fn declared_workflow_tools_api_rejects_an_empty_integration_document() {
    assert_eq!(
        declared_workflow_tools_from_api(SessionIntegrationInput {
            version: 1,
            lifecycle_controller: None,
            tools: Vec::new(),
        })
        .expect_err("empty declared creation must fail")
        .kind,
        AgentApiErrorKind::InvalidRequest
    );
}

#[test]
fn run_terminal_notification_derives_destination_from_controller() {
    let controller = WorkflowEndpointRef {
        workflow_id: "controller-workflow-1".to_owned(),
        workflow_kind: "order.workflow".to_owned(),
    };
    assert_eq!(
        run_terminal_notify_intents(
            Some(&controller),
            Some(RunTerminalNotificationInput {
                token: "terminal-token-1".to_owned(),
            }),
            Vec::new(),
        )
        .expect("derive controller notification"),
        vec![harness::RunTerminalNotifyIntent {
            holder_workflow_id: "controller-workflow-1".to_owned(),
            token: "terminal-token-1".to_owned(),
        }]
    );

    assert_eq!(
        run_terminal_notify_intents(
            None,
            Some(RunTerminalNotificationInput {
                token: "terminal-token-1".to_owned(),
            }),
            Vec::new(),
        )
        .expect_err("notification without controller must fail")
        .kind,
        AgentApiErrorKind::InvalidRequest
    );
}

#[test]
fn skill_list_response_exposes_readable_locations() {
    let catalog_ref = BlobRef::from_bytes(b"catalog");
    let mut catalog = test_skill_catalog(
        &catalog_ref,
        vec![
            test_skill_metadata("skill:review", "review", true),
            test_skill_metadata("skill:deploy", "deploy", false),
        ],
    );
    catalog.warnings.push(tools::skills::SkillLoadWarning::new(
        "workspace",
        Some("/skills/broken".into()),
        tools::skills::SkillLoadWarningKind::MissingSkillDoc,
    ));
    let response = skill_list_response(Some(&catalog_ref), Some(&catalog));

    assert_eq!(response.catalogs[0].source, api::SkillCatalogSource::Vfs);
    assert_eq!(
        response.catalogs[0].availability,
        api::SkillCatalogAvailability::Available
    );
    assert_eq!(
        response.catalogs[0].warnings,
        vec!["workspace /skills/broken: missing SKILL.md"]
    );
    assert_eq!(
        response.catalogs[0].catalog_ref.as_deref(),
        Some(catalog_ref.as_str())
    );
    assert_eq!(response.catalogs[0].skills.len(), 2);
    assert_eq!(response.catalogs[0].skills[0].skill_id, "skill:review");
    assert!(response.catalogs[0].skills[0].enabled);
    assert_eq!(
        response.catalogs[0].skills[0].location,
        SkillLocationView {
            skill_dir_path: "/skills/system/review".into(),
            skill_doc_path: "/skills/system/review/SKILL.md".into(),
        }
    );
    assert_eq!(response.catalogs[0].skills[1].skill_id, "skill:deploy");
    assert!(!response.catalogs[0].skills[1].enabled);
}

#[test]
fn environment_activation_lowers_to_active_environment_command() {
    let environment_id = harness::EnvironmentId::new("local");
    let command = super::environments::activate_environment_command(environment_id.clone());

    assert!(matches!(
        command,
        CoreAgentCommand::SetActiveEnvironment { environment_id: actual }
            if actual == environment_id
    ));
}

#[test]
fn environment_deactivation_lowers_to_clear_active_environment_command() {
    let command = super::environments::deactivate_environment_command();

    assert!(matches!(command, CoreAgentCommand::ClearActiveEnvironment));
}

#[test]
fn declared_mcp_attachment_materializes_remote_tool() {
    let tool_id = ToolId::new("mcp_crm");
    let active = BTreeMap::new();
    let mut record = test_mcp_server_record("durable-crm-server", mcp::McpServerStatus::Active);
    record.default_server_label = "crm".to_owned();
    record.allowed_tools = Some(vec!["lookup_customer".to_owned()]);
    record.approval = mcp::McpApprovalPolicy::Never;
    record.defer_loading = Some(true);
    let attachment = harness::McpServerAttachment {
        server_id: "durable-crm-server".to_owned(),
        tools: None,
    };

    let tool = mcp_api::mcp_tool_from_config_attachment(&attachment, &record, None)
        .expect("materialize MCP tool from config attachment");
    let desired = BTreeMap::from([(tool.id.clone(), tool)]);
    let patch = temporal_workflow::session_toolset_patch(&active, &desired);
    let tools = patch.apply_to(&active).expect("apply MCP patch");

    let tool = tools.get(&tool_id).expect("MCP tool");
    let harness::ToolKind::RemoteMcp(spec) = &tool.kind else {
        panic!("expected remote MCP tool");
    };
    assert_eq!(spec.server_id, "durable-crm-server");
    assert_eq!(spec.server_label, "crm");
    assert_eq!(spec.allowed_tools, Some(vec!["lookup_customer".to_owned()]));
    assert_eq!(spec.approval, harness::RemoteMcpApprovalPolicy::Never);
    assert_eq!(spec.defer_loading, Some(true));
    // The workflow selects activity options from this alone: a remote call that
    // may have had an effect is never retried.
    assert_eq!(
        tool.execution,
        harness::ToolExecutionSpec::new(harness::ToolExecutionClass::RemoteInteractive, false)
    );
}

#[test]
fn mcp_attachment_subsets_constrain_every_execution_and_exposure_mode() {
    for (execution, exposure) in [
        (mcp::McpExecution::Provider, mcp::McpExposure::Inject),
        (mcp::McpExecution::Runtime, mcp::McpExposure::Inject),
        (mcp::McpExecution::Runtime, mcp::McpExposure::Search),
    ] {
        let mut record = test_mcp_server_record("crm", mcp::McpServerStatus::Active);
        record.execution = execution;
        record.exposure = exposure;
        record.allowed_tools = Some(vec!["search".into(), "delete_customer".into()]);
        let attachment = harness::McpServerAttachment {
            server_id: "crm".into(),
            tools: Some(vec!["search".into()]),
        };
        for allowlist in [record.allowed_tools.clone(), None] {
            record.allowed_tools = allowlist;
            let tool =
                mcp_api::mcp_tool_from_config_attachment(&attachment, &record, None).unwrap();
            let harness::ToolKind::RemoteMcp(spec) = tool.kind else {
                panic!("expected remote MCP tool");
            };
            assert_eq!(spec.allowed_tools, Some(vec!["search".into()]));
        }
        // Record edits must not let a retained session attachment restore revoked tools.
        record.allowed_tools = Some(vec!["delete_customer".into()]);
        let error =
            mcp_api::mcp_tool_from_config_attachment(&attachment, &record, None).unwrap_err();
        assert_eq!(error.kind, AgentApiErrorKind::InvalidRequest);

        let unrestricted_attachment = harness::McpServerAttachment {
            tools: None,
            ..attachment
        };
        let tool =
            mcp_api::mcp_tool_from_config_attachment(&unrestricted_attachment, &record, None)
                .unwrap();
        let harness::ToolKind::RemoteMcp(spec) = tool.kind else {
            panic!("expected remote MCP tool");
        };
        assert_eq!(spec.allowed_tools, record.allowed_tools);
    }
}

fn test_credential_record(
    credential_id: &str,
    provider_kind: credentials::CredentialProviderKind,
    status: credentials::CredentialStatus,
    audience: Option<&str>,
) -> credentials::CredentialRecord {
    credentials::CreateCredentialRecord {
        credential_id: credentials::CredentialId::new(credential_id),
        provider_id: "static".to_owned(),
        provider_kind,
        exposure: credentials::CredentialExposure::Brokered,
        created_by: Attribution::Local,
        display_name: None,
        subject_hint: None,
        scopes: Vec::new(),
        audience: audience.map(str::to_owned),
        access_token_secret: Some(credentials::SecretId::new("authsec_1")),
        refresh_token_secret: None,
        oauth_client: None,
        expires_at_ms: None,
        status,
        metadata: serde_json::Value::Object(Default::default()),
        created_at_ms: 1,
    }
    .into_record()
}

#[test]
fn credential_leases_require_creation_time_retrievable_exposure() {
    let brokered = test_credential_record(
        "cred_brokered",
        credentials::CredentialProviderKind::StaticToken,
        credentials::CredentialStatus::Active,
        None,
    );
    let mut retrievable = brokered.clone();
    retrievable.exposure = credentials::CredentialExposure::Retrievable;

    let error =
        require_retrievable_credential(&brokered).expect_err("brokered credential must reject");
    assert_eq!(error.kind, AgentApiErrorKind::Rejected);
    require_retrievable_credential(&retrievable).expect("retrievable credential accepted");
}

#[test]
fn a_lease_of_a_credential_without_a_value_is_rejected_with_why() {
    let error = map_credential_broker_error(credentials::CredentialBrokerError::ValueNotSet {
        credential_id: credentials::CredentialId::new("tracker-token"),
    });
    assert_eq!(error.kind, AgentApiErrorKind::Rejected);
    assert_eq!(
        error.message,
        "credential tracker-token has no value yet; set it under Credentials or with lightspeed credential replace"
    );
}

fn mcp_config_attachment() -> harness::McpServerAttachment {
    harness::McpServerAttachment {
        server_id: "crm".to_owned(),
        tools: None,
    }
}

#[test]
fn mcp_server_put_enforces_required_and_optional_binding_states() {
    let mut required = test_mcp_server_put("crm", mcp::McpServerStatus::Active);
    required.auth_policy = mcp::McpServerAuthPolicy::RequiredBearer;
    let error = mcp_api::validate_mcp_server_credential(&required, None)
        .expect_err("active required-auth server must have a binding");
    assert_eq!(error.kind, api::AgentApiErrorKind::Rejected);

    required.status = mcp::McpServerStatus::NeedsAuthConfig;
    mcp_api::validate_mcp_server_credential(&required, None)
        .expect("pre-login required-auth server may be unbound");

    let mut optional = test_mcp_server_put("public", mcp::McpServerStatus::Active);
    optional.auth_policy = mcp::McpServerAuthPolicy::OptionalBearer;
    mcp_api::validate_mcp_server_credential(&optional, None)
        .expect("optional-auth server may be active and unbound");
}

/// The draft of a declaration of `credential_id`, as a create would validate it.
async fn token_declaration(
    credential_id: &str,
    exposure: api::CredentialExposure,
    provider_id: Option<&str>,
) -> credentials_api::CredentialDraft {
    let params = api::CredentialCreateParams {
        vault: "6f9619ff-8b86-4011-b42d-00cf4fc964ff".to_owned(),
        credential_id: Some(credential_id.to_owned()),
        provider_id: provider_id.map(str::to_owned),
        exposure,
        secret: "new-token".to_owned(),
        display_name: Some("Tracker".to_owned()),
        subject_hint: None,
        scopes: vec!["read".to_owned()],
        audience: Some("https://tracker.example.com".to_owned()),
        expires_at_ms: Some(5_000),
        metadata: Some(serde_json::json!({"owner": "ops"})),
        oauth: None,
    };
    // The draft records who is declaring, so it needs a caller.
    crate::gateway::request_context::with_request_context(
        crate::gateway::request_context::RequestContext::local(api::AccessScope::Deployment),
        async move { credentials_api::credential_create_draft(params, 4_000) },
    )
    .await
    .expect("valid declaration")
}

#[tokio::test(flavor = "current_thread")]
async fn a_token_declaration_writes_settings_over_active_token_credentials_only() {
    let token = test_credential_record(
        "cred_upstream",
        credentials::CredentialProviderKind::StaticToken,
        credentials::CredentialStatus::Active,
        Some("https://tracker.example.com"),
    );
    let expected = token
        .access_token_secret
        .clone()
        .expect("token has a value");
    let draft = token_declaration(
        "cred_upstream",
        api::CredentialExposure::Brokered,
        Some(&token.provider_id),
    )
    .await;
    let (held, update) = credentials_api::token_credential_update(&token, &draft, 4_000)
        .expect("an active token credential can be declared");
    assert_eq!(held.as_ref(), Some(&expected));
    // The update keeps pointing at the held value; the caller swaps in the
    // new sealed secret only when the token differs.
    assert_eq!(update.access_token_secret.as_ref(), Some(&expected));
    let secret = draft.secret.as_ref().expect("an import carries its token");
    assert_ne!(secret.secret_id, expected);
    assert_eq!(secret.secret_kind, credentials::SECRET_KIND_STATIC_TOKEN);
    assert_eq!(update.display_name.as_deref(), Some("Tracker"));
    assert_eq!(update.scopes, ["read"]);
    assert_eq!(update.metadata, serde_json::json!({"owner": "ops"}));
    assert_eq!(update.expires_at_ms, Some(5_000));
    let declared = update.apply(&token);
    assert_eq!(declared.created_at_ms, token.created_at_ms);
    assert_eq!(declared.created_by, token.created_by);
    assert_eq!(declared.status, token.status);
    assert!(
        format!(
            "{:?}",
            api::CredentialPutParams {
                vault: "6f9619ff-8b86-4011-b42d-00cf4fc964ff".to_owned(),
                credential_id: "cred_upstream".to_owned(),
                provider_id: None,
                exposure: api::CredentialExposure::Brokered,
                secret: Some("never-logged".to_owned()),
                display_name: None,
                subject_hint: None,
                scopes: Vec::new(),
                audience: None,
                expires_at_ms: None,
                metadata: None,
                dry_run: false,
            }
        )
        .contains("<redacted>")
    );

    // What a declaration never changes is a conflict.
    for (kind, status) in [
        (
            credentials::CredentialProviderKind::McpOAuth,
            credentials::CredentialStatus::Active,
        ),
        (
            credentials::CredentialProviderKind::GitHubApp,
            credentials::CredentialStatus::Active,
        ),
        (
            credentials::CredentialProviderKind::StaticToken,
            credentials::CredentialStatus::Revoked,
        ),
    ] {
        let credential = test_credential_record("cred_other", kind, status, None);
        let draft = token_declaration(
            "cred_other",
            api::CredentialExposure::Brokered,
            Some(&credential.provider_id),
        )
        .await;
        let error = credentials_api::token_credential_update(&credential, &draft, 4_000)
            .expect_err("refused declaration");
        assert_eq!(
            error.kind,
            AgentApiErrorKind::Conflict,
            "{kind:?} {status:?}"
        );
    }
    for draft in [
        token_declaration(
            "cred_upstream",
            api::CredentialExposure::Retrievable,
            Some(&token.provider_id),
        )
        .await,
        token_declaration(
            "cred_upstream",
            api::CredentialExposure::Brokered,
            Some("another-provider"),
        )
        .await,
    ] {
        let error = credentials_api::token_credential_update(&token, &draft, 4_000)
            .expect_err("exposure and provider never change");
        assert_eq!(error.kind, AgentApiErrorKind::Conflict);
    }
}

fn tracker_put(token: Option<&str>, display_name: &str, dry_run: bool) -> CredentialPutParams {
    CredentialPutParams {
        vault: "6f9619ff-8b86-4011-b42d-00cf4fc964ff".to_owned(),
        credential_id: "tracker-token".to_owned(),
        provider_id: None,
        exposure: api::CredentialExposure::Brokered,
        secret: token.map(str::to_owned),
        display_name: Some(display_name.to_owned()),
        subject_hint: None,
        scopes: Vec::new(),
        audience: None,
        expires_at_ms: None,
        metadata: None,
        dry_run,
    }
}

/// `credentials/put` as the gateway runs it, over the given stores.
async fn declare_tracker(
    credentials: &dyn credentials::CredentialStore,
    secrets: &dyn credentials::SecretStore,
    params: CredentialPutParams,
    now_ms: i64,
) -> Result<CredentialPutResponse, AgentApiError> {
    declare_tracker_in(credentials, secrets, params, now_ms, false).await
}

/// [`declare_tracker`] in a universe's own vault or a shared one.
async fn declare_tracker_in(
    credentials: &dyn credentials::CredentialStore,
    secrets: &dyn credentials::SecretStore,
    params: CredentialPutParams,
    now_ms: i64,
    shared_vault: bool,
) -> Result<CredentialPutResponse, AgentApiError> {
    let dry_run = params.dry_run;
    // The draft records who is declaring, so it needs a caller.
    let draft = crate::gateway::request_context::with_request_context(
        crate::gateway::request_context::RequestContext::local(api::AccessScope::Deployment),
        async move { credentials_api::credential_put_draft(params, now_ms) },
    )
    .await?;
    credentials_api::declare_token_credential(
        credentials,
        secrets,
        draft,
        dry_run,
        now_ms,
        uuid::Uuid::from_u128(1),
        shared_vault,
    )
    .await
}

async fn stored_value(
    credentials: &dyn credentials::CredentialStore,
    secrets: &dyn credentials::SecretStore,
) -> Option<String> {
    let credential = credentials
        .read_credential(&credentials::CredentialId::new("tracker-token"))
        .await
        .expect("the credential exists");
    let secret_id = credential.access_token_secret?;
    let (_, value) = secrets.read_secret(&secret_id).await.expect("value");
    Some(value.expose().to_owned())
}

#[tokio::test(flavor = "current_thread")]
async fn a_token_credential_is_declared_without_its_value_and_gets_one_later() {
    let credentials = credentials::InMemoryCredentialStore::new();
    let secrets = credentials::InMemorySecretStore::new();
    let missing = || async {
        matches!(
            credentials
                .read_credential(&credentials::CredentialId::new("tracker-token"))
                .await,
            Err(credentials::CredentialRegistryError::CredentialNotFound { .. })
        )
    };

    // Missing, no token: a dry run says it would be created without a value
    // and writes nothing.
    let preview = declare_tracker(
        &credentials,
        &secrets,
        tracker_put(None, "Tracker", true),
        4_000,
    )
    .await
    .expect("dry run");
    assert!(preview.created && !preview.secret_replaced);
    assert!(!preview.credential.has_secret);
    assert_eq!(preview.credential.status, api::CredentialStatus::Active);
    assert!(missing().await);

    // Created without a value, and still active.
    let created = declare_tracker(
        &credentials,
        &secrets,
        tracker_put(None, "Tracker", false),
        4_000,
    )
    .await
    .expect("create without a value");
    assert!(created.created && !created.secret_replaced);
    assert!(!created.credential.has_secret);
    assert_eq!(created.credential.status, api::CredentialStatus::Active);
    assert_eq!(stored_value(&credentials, &secrets).await, None);

    // Exists without a value, no token, same settings: unchanged.
    let same = declare_tracker(
        &credentials,
        &secrets,
        tracker_put(None, "Tracker", false),
        5_000,
    )
    .await
    .expect("declare again");
    assert!(!same.created && !same.secret_replaced);
    assert_eq!(
        same.credential.updated_at_ms,
        created.credential.updated_at_ms
    );

    // Exists without a value, no token, other settings: they change and it
    // still has no value; a dry run only reports it.
    let preview = declare_tracker(
        &credentials,
        &secrets,
        tracker_put(None, "Issues", true),
        5_000,
    )
    .await
    .expect("dry run");
    assert_eq!(preview.credential.display_name.as_deref(), Some("Issues"));
    assert!(!preview.secret_replaced && !preview.credential.has_secret);
    let renamed = declare_tracker(
        &credentials,
        &secrets,
        tracker_put(None, "Issues", false),
        5_000,
    )
    .await
    .expect("rename without a value");
    assert!(!renamed.created && !renamed.secret_replaced);
    assert_eq!(renamed.credential.display_name.as_deref(), Some("Issues"));
    assert!(!renamed.credential.has_secret);

    // Exists without a value, with a token: the first value is set. A dry
    // run reports it without storing it.
    let preview = declare_tracker(
        &credentials,
        &secrets,
        tracker_put(Some("first-token"), "Issues", true),
        6_000,
    )
    .await
    .expect("dry run");
    assert!(!preview.created && preview.secret_replaced);
    assert!(preview.credential.has_secret);
    assert_eq!(stored_value(&credentials, &secrets).await, None);
    let set = declare_tracker(
        &credentials,
        &secrets,
        tracker_put(Some("first-token"), "Issues", false),
        6_000,
    )
    .await
    .expect("set the first value");
    assert!(!set.created && set.secret_replaced);
    assert!(set.credential.has_secret);
    assert_eq!(
        stored_value(&credentials, &secrets).await.as_deref(),
        Some("first-token")
    );

    // Exists with a value, the same token: unchanged.
    let same = declare_tracker(
        &credentials,
        &secrets,
        tracker_put(Some("first-token"), "Issues", false),
        7_000,
    )
    .await
    .expect("declare again");
    assert!(!same.created && !same.secret_replaced);
    assert_eq!(same.credential.updated_at_ms, set.credential.updated_at_ms);

    // Exists with a value, no token: unchanged with its settings, and other
    // settings change while the value is kept.
    let same = declare_tracker(
        &credentials,
        &secrets,
        tracker_put(None, "Issues", false),
        7_000,
    )
    .await
    .expect("declare without the token");
    assert!(!same.created && !same.secret_replaced);
    assert_eq!(same.credential.updated_at_ms, set.credential.updated_at_ms);
    let renamed = declare_tracker(
        &credentials,
        &secrets,
        tracker_put(None, "Tracker", false),
        7_000,
    )
    .await
    .expect("rename keeping the value");
    assert!(!renamed.secret_replaced && renamed.credential.has_secret);
    assert_eq!(renamed.credential.display_name.as_deref(), Some("Tracker"));
    assert_eq!(
        stored_value(&credentials, &secrets).await.as_deref(),
        Some("first-token")
    );
}

#[tokio::test(flavor = "current_thread")]
async fn a_token_credential_declared_with_its_value_is_created_with_it() {
    let credentials = credentials::InMemoryCredentialStore::new();
    let secrets = credentials::InMemorySecretStore::new();
    let created = declare_tracker(
        &credentials,
        &secrets,
        tracker_put(Some("tracker-token-value"), "Tracker", false),
        4_000,
    )
    .await
    .expect("create with a value");
    assert!(created.created && !created.secret_replaced);
    assert!(created.credential.has_secret);
    assert_eq!(
        stored_value(&credentials, &secrets).await.as_deref(),
        Some("tracker-token-value")
    );
}

#[tokio::test(flavor = "current_thread")]
async fn a_dry_run_in_a_shared_vault_refuses_a_brokered_credential_without_an_audience() {
    let credentials = credentials::InMemoryCredentialStore::new();
    let secrets = credentials::InMemorySecretStore::new();
    let refused = |result: Result<CredentialPutResponse, AgentApiError>| {
        let error = result.expect_err("refused in a shared vault");
        assert_eq!(error.kind, AgentApiErrorKind::InvalidRequest);
        assert_eq!(
            error.message,
            credentials::SHARED_VAULT_BROKERED_AUDIENCE_REQUIRED
        );
    };

    // A new brokered credential without an audience: the dry run refuses it
    // as the write would.
    refused(
        declare_tracker_in(
            &credentials,
            &secrets,
            tracker_put(None, "Tracker", true),
            4_000,
            true,
        )
        .await,
    );
    // The same declaration is fine in a universe's own vault.
    declare_tracker_in(
        &credentials,
        &secrets,
        tracker_put(None, "Tracker", true),
        4_000,
        false,
    )
    .await
    .expect("own vault dry run");

    // An existing credential with an audience: a dry run that drops it is
    // refused too, and one that keeps it passes.
    let with_audience = |dry_run| CredentialPutParams {
        vault: "6f9619ff-8b86-4011-b42d-00cf4fc964ff".to_owned(),
        audience: Some("https://tracker.example.com".to_owned()),
        ..tracker_put(None, "Tracker", dry_run)
    };
    declare_tracker_in(&credentials, &secrets, with_audience(false), 4_000, true)
        .await
        .expect("a brokered credential with an audience");
    refused(
        declare_tracker_in(
            &credentials,
            &secrets,
            tracker_put(None, "Issues", true),
            5_000,
            true,
        )
        .await,
    );
    let preview = declare_tracker_in(&credentials, &secrets, with_audience(true), 5_000, true)
        .await
        .expect("dry run keeping the audience");
    assert!(!preview.created);
}

/// A secret store that lets another writer give the credential a value
/// right after this declaration stored its own, before it is written.
struct RacingSecrets<'a> {
    inner: credentials::InMemorySecretStore,
    credentials: &'a credentials::InMemoryCredentialStore,
    stored: std::sync::Mutex<Vec<credentials::SecretId>>,
}

#[async_trait::async_trait]
impl credentials::SecretStore for RacingSecrets<'_> {
    async fn put_secret(
        &self,
        record: credentials::PutSecretRecord,
    ) -> Result<credentials::SecretRecordMeta, credentials::CredentialRegistryError> {
        self.stored.lock().unwrap().push(record.secret_id.clone());
        let meta = self.inner.put_secret(record).await?;
        let credential_id = credentials::CredentialId::new("tracker-token");
        let current = self.credentials.read_credential(&credential_id).await?;
        let raced = self
            .credentials
            .update_token_credential(
                &credential_id,
                current.access_token_secret.as_ref(),
                credentials::TokenCredentialUpdate {
                    access_token_secret: Some(credentials::SecretId::new("authsec_racer")),
                    display_name: current.display_name,
                    subject_hint: current.subject_hint,
                    scopes: current.scopes,
                    audience: current.audience,
                    metadata: current.metadata,
                    expires_at_ms: current.expires_at_ms,
                    updated_at_ms: current.updated_at_ms,
                },
            )
            .await?;
        assert!(raced.is_some(), "the other writer goes first");
        Ok(meta)
    }

    async fn read_secret(
        &self,
        secret_id: &credentials::SecretId,
    ) -> Result<
        (credentials::SecretRecordMeta, credentials::SecretValue),
        credentials::CredentialRegistryError,
    > {
        self.inner.read_secret(secret_id).await
    }

    async fn delete_secret(
        &self,
        secret_id: &credentials::SecretId,
    ) -> Result<(), credentials::CredentialRegistryError> {
        self.inner.delete_secret(secret_id).await
    }
}

#[tokio::test(flavor = "current_thread")]
async fn setting_a_first_value_loses_to_a_concurrent_one_and_cleans_up() {
    let credentials = credentials::InMemoryCredentialStore::new();
    let plain = credentials::InMemorySecretStore::new();
    declare_tracker(
        &credentials,
        &plain,
        tracker_put(None, "Tracker", false),
        4_000,
    )
    .await
    .expect("create without a value");
    let secrets = RacingSecrets {
        inner: credentials::InMemorySecretStore::new(),
        credentials: &credentials,
        stored: Default::default(),
    };

    let error = declare_tracker(
        &credentials,
        &secrets,
        tracker_put(Some("first-token"), "Tracker", false),
        5_000,
    )
    .await
    .expect_err("another writer set a value first");
    assert_eq!(error.kind, AgentApiErrorKind::Conflict);
    // The other writer's value stands, and this declaration's is removed.
    assert_eq!(
        credentials
            .read_credential(&credentials::CredentialId::new("tracker-token"))
            .await
            .expect("read")
            .access_token_secret,
        Some(credentials::SecretId::new("authsec_racer"))
    );
    let ours = secrets.stored.lock().unwrap().clone();
    assert_eq!(ours.len(), 1);
    assert!(matches!(
        secrets.inner.read_secret(&ours[0]).await,
        Err(credentials::CredentialRegistryError::SecretNotFound { .. })
    ));
}

fn header_input(headers: serde_json::Value) -> api::McpServerInput {
    serde_json::from_value(serde_json::json!({
        "serverId": "gateway",
        "serverUrl": "https://gateway.example.com/mcp",
        "defaultServerLabel": "gateway",
        "execution": "runtime",
        "headers": headers,
    }))
    .expect("valid MCP server input")
}

#[test]
fn mcp_server_put_lowercases_header_names_and_refuses_case_duplicates() {
    let (record, vaults) = mcp_api::put_mcp_server_record(
        header_input(serde_json::json!({
            "X-Upstream-Url": {"type": "literal", "value": "https://tracker.example.com"},
            "X-Upstream-Token": {"type": "credential", "credentialId": "cred_upstream"},
            "X-Shared-Token": {"type": "credential", "credentialId": "cred_shared", "vault": "team"},
        })),
        1,
    )
    .expect("headers convert");
    // The vaults the writer named are resolved before the row is written.
    assert_eq!(
        vaults,
        mcp_api::McpServerVaultReferences {
            credential: None,
            headers: BTreeMap::from([("x-shared-token".to_owned(), "team".to_owned())]),
        }
    );
    assert_eq!(record.headers["x-shared-token"].vault_id(), None);
    assert_eq!(
        record.headers.keys().collect::<Vec<_>>(),
        vec!["x-shared-token", "x-upstream-token", "x-upstream-url"]
    );
    assert_eq!(
        record.headers["x-upstream-token"].credential_id(),
        Some(&credentials::CredentialId::new("cred_upstream"))
    );

    let error = mcp_api::put_mcp_server_record(
        header_input(serde_json::json!({
            "X-Tenant": {"type": "literal", "value": "a"},
            "x-tenant": {"type": "literal", "value": "b"},
        })),
        1,
    )
    .expect_err("case-insensitive duplicate");
    assert_eq!(error.kind, AgentApiErrorKind::InvalidRequest);

    let error = mcp_api::put_mcp_server_record(
        header_input(serde_json::json!({
            "Authorization": {"type": "literal", "value": "Token x"},
        })),
        1,
    )
    .expect_err("reserved header");
    assert_eq!(error.kind, AgentApiErrorKind::InvalidRequest);
}

#[test]
fn mcp_server_headers_that_carry_a_secret_take_only_a_credential() {
    for headers in [
        serde_json::json!({ "api-key": { "type": "literal", "value": "sk-plain" } }),
        serde_json::json!({ "X-Api-Key": { "type": "literal", "value": "sk-plain" } }),
        // The transport owns this one whatever the value source.
        serde_json::json!({
            "Proxy-Authorization": { "type": "credential", "credentialId": "cred_1" },
        }),
    ] {
        let error = mcp_api::put_mcp_server_record(header_input(headers.clone()), 1)
            .expect_err("refused headers");
        assert_eq!(error.kind, AgentApiErrorKind::InvalidRequest, "{headers}");
    }

    let (record, _) = mcp_api::put_mcp_server_record(
        header_input(serde_json::json!({
            "X-Api-Key": { "type": "credential", "credentialId": "cred_upstream" },
        })),
        1,
    )
    .expect("a credential under a name that carries a secret");
    assert_eq!(
        record.headers["x-api-key"].credential_id(),
        Some(&credentials::CredentialId::new("cred_upstream"))
    );
}

#[test]
fn mcp_header_credentials_must_be_active_static_tokens_covering_the_server() {
    let (record, _) = mcp_api::put_mcp_server_record(header_input(serde_json::json!({})), 1)
        .expect("server converts");
    let header = "x-upstream-token";
    let credential =
        |kind, status, audience| test_credential_record("cred_upstream", kind, status, audience);

    let check = |credential: &credentials::CredentialRecord| {
        validate_header_credential(
            &mcp::MCP_SERVER_HEADER_POLICY,
            header,
            &record.server_url,
            credential,
        )
    };

    check(&credential(
        credentials::CredentialProviderKind::StaticToken,
        credentials::CredentialStatus::Active,
        Some("https://gateway.example.com"),
    ))
    .expect("an active static token covering the URL is accepted");

    for (kind, status, audience) in [
        (
            credentials::CredentialProviderKind::McpOAuth,
            credentials::CredentialStatus::Active,
            None,
        ),
        (
            credentials::CredentialProviderKind::StaticToken,
            credentials::CredentialStatus::Revoked,
            None,
        ),
        (
            credentials::CredentialProviderKind::StaticToken,
            credentials::CredentialStatus::Active,
            Some("https://elsewhere.example.com"),
        ),
    ] {
        let error =
            check(&credential(kind, status, audience)).expect_err("refused header credential");
        assert_eq!(
            error.kind,
            AgentApiErrorKind::Rejected,
            "{kind:?} {status:?}"
        );
    }
}

#[test]
fn mcp_server_view_returns_header_names_and_credential_ids_only() {
    let mut record = test_mcp_server_record("gateway", mcp::McpServerStatus::Active);
    record.headers.insert(
        "x-upstream-token".to_owned(),
        credentials::RequestHeaderValue::Credential {
            credential_id: credentials::CredentialId::new("cred_upstream"),
            vault_id: Some(uuid::Uuid::from_u128(10)),
        },
    );
    let view = serde_json::to_value(mcp_server_view(record)).expect("serialize view");
    assert_eq!(
        view["headers"],
        serde_json::json!({
            "x-upstream-token": {
                "type": "credential",
                "credentialId": "cred_upstream",
                "vault": uuid::Uuid::from_u128(10).to_string(),
            }
        })
    );
}

fn model_endpoint_draft(
    headers: serde_json::Value,
) -> Result<github_api::CredentialProviderCreateDraft, AgentApiError> {
    let config = serde_json::from_value(serde_json::json!({
        "type": "modelEndpoint",
        "endpoint": {
            "baseUrl": "https://router.example/v1",
            "headers": headers,
            "apiKinds": ["openai:completions"],
        },
    }))
    .expect("provider config input");
    credential_provider_create_draft(
        CredentialProviderCreateParams {
            vault: "6f9619ff-8b86-4011-b42d-00cf4fc964ff".to_owned(),
            provider_id: Some("router".to_owned()),
            display_name: None,
            config,
            secret: None,
            bindable: None,
        },
        1,
    )
}

#[test]
fn model_endpoint_headers_normalize_names_and_keep_their_value_source() {
    let draft = model_endpoint_draft(serde_json::json!({
        "X-Title": { "type": "literal", "value": "Lightspeed" },
        "X-Api-Key": { "type": "credential", "credentialId": "cred_router" },
    }))
    .expect("headers convert");
    let endpoint = draft
        .provider
        .config
        .model_endpoint()
        .expect("model endpoint");
    assert_eq!(
        endpoint.headers.get("x-title"),
        Some(&credentials::RequestHeaderValue::Literal {
            value: "Lightspeed".to_owned(),
        })
    );
    assert_eq!(
        endpoint.headers.get("x-api-key"),
        Some(&credentials::RequestHeaderValue::Credential {
            credential_id: credentials::CredentialId::new("cred_router"),
            vault_id: None,
        })
    );

    // Reads return header names, literal values and credential ids, never a token.
    let vault_id = uuid::Uuid::from_u128(1);
    let view = serde_json::to_value(credential_provider_view(
        draft.provider.into_record(),
        vault_id,
    ))
    .expect("serialize view");
    assert_eq!(view["providerId"], "model:router");
    assert_eq!(view["vault"], vault_id.to_string());
    assert_eq!(view["bindable"], true);
    assert_eq!(
        view["config"]["endpoint"]["headers"],
        serde_json::json!({
            "x-api-key": { "type": "credential", "credentialId": "cred_router" },
            "x-title": { "type": "literal", "value": "Lightspeed" },
        })
    );
}

#[test]
fn model_endpoint_headers_refuse_plain_secrets_duplicates_and_reserved_names() {
    for headers in [
        // Names that carry a secret take a credential, never a plain value.
        serde_json::json!({ "api-key": { "type": "literal", "value": "sk-plain" } }),
        serde_json::json!({ "X-Api-Key": { "type": "literal", "value": "sk-plain" } }),
        serde_json::json!({ "Proxy-Authorization": { "type": "literal", "value": "Basic abc" } }),
        // The transport owns Authorization whatever the value source.
        serde_json::json!({ "Authorization": { "type": "credential", "credentialId": "cred_1" } }),
        // One header spelled in two cases.
        serde_json::json!({
            "x-title": { "type": "literal", "value": "a" },
            "X-Title": { "type": "literal", "value": "b" },
        }),
        serde_json::json!({ "x-token": { "type": "credential", "credentialId": "not a credential id" } }),
        // A provider's header uses a credential of the provider's own vault.
        serde_json::json!({
            "x-token": { "type": "credential", "credentialId": "cred_1", "vault": "team" },
        }),
    ] {
        let error = model_endpoint_draft(headers.clone()).expect_err("refused headers");
        assert_eq!(error.kind, AgentApiErrorKind::InvalidRequest, "{headers}");
    }
}

#[test]
fn model_endpoint_header_credentials_must_be_active_static_tokens_covering_the_endpoint() {
    let draft = model_endpoint_draft(serde_json::json!({})).expect("endpoint converts");
    let endpoint = draft
        .provider
        .config
        .model_endpoint()
        .expect("model endpoint");
    let header = "x-api-key";
    let credential =
        |kind, status, audience| test_credential_record("cred_router", kind, status, audience);

    let check = |credential: &credentials::CredentialRecord| {
        validate_header_credential(
            &credentials::MODEL_ENDPOINT_HEADER_POLICY,
            header,
            &endpoint.base_url,
            credential,
        )
    };

    for audience in [None, Some("https://router.example")] {
        check(&credential(
            credentials::CredentialProviderKind::StaticToken,
            credentials::CredentialStatus::Active,
            audience,
        ))
        .expect("an active static token covering the endpoint is accepted");
    }

    for (kind, status, audience) in [
        (
            credentials::CredentialProviderKind::CustomOAuth,
            credentials::CredentialStatus::Active,
            None,
        ),
        (
            credentials::CredentialProviderKind::StaticToken,
            credentials::CredentialStatus::Revoked,
            None,
        ),
        (
            credentials::CredentialProviderKind::StaticToken,
            credentials::CredentialStatus::Active,
            Some("https://elsewhere.example.com"),
        ),
    ] {
        let error =
            check(&credential(kind, status, audience)).expect_err("refused header credential");
        assert_eq!(
            error.kind,
            AgentApiErrorKind::Rejected,
            "{kind:?} {status:?}"
        );
    }
}

#[test]
fn mcp_attachment_leaves_url_and_credential_out_of_durable_state() {
    let mut record = test_mcp_server_record("crm", mcp::McpServerStatus::Active);
    record.server_url = "https://crm.example.com/s/PATH_SECRET/mcp?api_key=QUERY_SECRET".to_owned();
    record.auth_policy = mcp::McpServerAuthPolicy::RequiredBearer;
    record.credential_id = Some(credentials::CredentialId::new("cred_1"));
    record.allow_private_network = true;
    let credential = test_credential_record(
        "cred_1",
        credentials::CredentialProviderKind::StaticToken,
        credentials::CredentialStatus::Active,
        Some("https://crm.example.com"),
    );

    let tool = mcp_api::mcp_tool_from_config_attachment(
        &mcp_config_attachment(),
        &record,
        Some(&credential),
    )
    .expect("materialize MCP tool with credential");

    let durable = serde_json::to_value(&tool).expect("durable spec");
    let spec = &durable["kind"]["remote_mcp"];
    assert_eq!(spec["server_id"], "crm");
    for fact in [
        "server_url",
        "allow_private_network",
        "auth_ref",
        "auth_required",
    ] {
        assert!(spec.get(fact).is_none(), "{fact} is durable: {spec}");
    }
    assert!(!durable.to_string().contains("SECRET"));
}

#[test]
fn mcp_attachment_rejects_revoked_credential() {
    let mut record = test_mcp_server_record("crm", mcp::McpServerStatus::Active);
    record.auth_policy = mcp::McpServerAuthPolicy::RequiredBearer;
    record.credential_id = Some(credentials::CredentialId::new("cred_1"));
    let credential = test_credential_record(
        "cred_1",
        credentials::CredentialProviderKind::StaticToken,
        credentials::CredentialStatus::Revoked,
        None,
    );

    let error = mcp_api::mcp_tool_from_config_attachment(
        &mcp_config_attachment(),
        &record,
        Some(&credential),
    )
    .expect_err("revoked credential must be rejected");

    assert_eq!(error.kind, api::AgentApiErrorKind::Rejected);
}

#[test]
fn mcp_attachment_rejects_credential_kind_incompatible_with_auth_policy() {
    let mut record = test_mcp_server_record("crm", mcp::McpServerStatus::Active);
    record.auth_policy = mcp::McpServerAuthPolicy::RequiredOAuth {
        resource: "https://crm.example.com".to_owned(),
        scopes_default: Vec::new(),
        protected_resource_metadata_url: None,
        authorization_server: None,
    };
    record.credential_id = Some(credentials::CredentialId::new("cred_1"));
    let credential = test_credential_record(
        "cred_1",
        credentials::CredentialProviderKind::StaticToken,
        credentials::CredentialStatus::Active,
        None,
    );

    let error = mcp_api::mcp_tool_from_config_attachment(
        &mcp_config_attachment(),
        &record,
        Some(&credential),
    )
    .expect_err("bearer credential must not satisfy OAuth policy");

    assert_eq!(error.kind, api::AgentApiErrorKind::Rejected);
}

#[test]
fn mcp_attachment_rejects_credential_audience_that_does_not_cover_server() {
    let mut record = test_mcp_server_record("crm", mcp::McpServerStatus::Active);
    record.auth_policy = mcp::McpServerAuthPolicy::OptionalBearer;
    record.credential_id = Some(credentials::CredentialId::new("cred_1"));
    let credential = test_credential_record(
        "cred_1",
        credentials::CredentialProviderKind::StaticToken,
        credentials::CredentialStatus::Active,
        Some("https://other.example.com"),
    );

    let error = mcp_api::mcp_tool_from_config_attachment(
        &mcp_config_attachment(),
        &record,
        Some(&credential),
    )
    .expect_err("audience mismatch must be rejected");

    assert_eq!(error.kind, api::AgentApiErrorKind::Rejected);
}

#[test]
fn mcp_server_rejects_credential_audience_that_does_not_cover_oauth_resource() {
    let mut record = test_mcp_server_record("crm", mcp::McpServerStatus::Active);
    record.auth_policy = mcp::McpServerAuthPolicy::RequiredOAuth {
        resource: "https://resource.example.com/mcp".to_owned(),
        scopes_default: Vec::new(),
        protected_resource_metadata_url: None,
        authorization_server: None,
    };
    record.credential_id = Some(credentials::CredentialId::new("cred_1"));
    let credential = test_credential_record(
        "cred_1",
        credentials::CredentialProviderKind::McpOAuth,
        credentials::CredentialStatus::Active,
        Some("https://crm.example.com"),
    );

    let error = mcp_api::mcp_tool_from_config_attachment(
        &mcp_config_attachment(),
        &record,
        Some(&credential),
    )
    .expect_err("credential audience must cover the OAuth resource as well as the server URL");

    assert_eq!(error.kind, api::AgentApiErrorKind::Rejected);
}

#[test]
fn two_server_ids_can_share_an_endpoint_with_distinct_credentials() {
    let mut work = test_mcp_server_record("crm_work", mcp::McpServerStatus::Active);
    work.server_url = "https://crm.example.com/mcp".to_owned();
    work.auth_policy = mcp::McpServerAuthPolicy::RequiredBearer;
    work.credential_id = Some(credentials::CredentialId::new("cred_work"));
    let work_credential = test_credential_record(
        "cred_work",
        credentials::CredentialProviderKind::StaticToken,
        credentials::CredentialStatus::Active,
        Some("https://crm.example.com"),
    );

    let mut personal = test_mcp_server_record("crm_personal", mcp::McpServerStatus::Active);
    personal.server_url = work.server_url.clone();
    personal.auth_policy = mcp::McpServerAuthPolicy::RequiredBearer;
    personal.credential_id = Some(credentials::CredentialId::new("cred_personal"));
    let personal_credential = test_credential_record(
        "cred_personal",
        credentials::CredentialProviderKind::StaticToken,
        credentials::CredentialStatus::Active,
        Some("https://crm.example.com"),
    );

    let mut work_attachment = mcp_config_attachment();
    work_attachment.server_id = "crm_work".to_owned();
    let mut personal_attachment = mcp_config_attachment();
    personal_attachment.server_id = "crm_personal".to_owned();
    let work_tool =
        mcp_api::mcp_tool_from_config_attachment(&work_attachment, &work, Some(&work_credential))
            .expect("work");
    let personal_tool = mcp_api::mcp_tool_from_config_attachment(
        &personal_attachment,
        &personal,
        Some(&personal_credential),
    )
    .expect("personal");
    let desired = BTreeMap::from([
        (work_tool.id.clone(), work_tool),
        (personal_tool.id.clone(), personal_tool),
    ]);

    let tools = temporal_workflow::session_toolset_patch(&BTreeMap::new(), &desired)
        .apply_to(&BTreeMap::new())
        .expect("both identities may coexist when their server labels differ");
    assert_eq!(tools.len(), 2);
}

#[test]
fn mcp_attachment_rejects_credential_for_no_auth_server() {
    let record = test_mcp_server_record("crm", mcp::McpServerStatus::Active);
    let credential = test_credential_record(
        "cred_1",
        credentials::CredentialProviderKind::StaticToken,
        credentials::CredentialStatus::Active,
        None,
    );

    let error = mcp_api::mcp_tool_from_config_attachment(
        &mcp_config_attachment(),
        &record,
        Some(&credential),
    )
    .expect_err("credential on no-auth server must be rejected");

    assert_eq!(error.kind, api::AgentApiErrorKind::InvalidRequest);
}

#[test]
fn mcp_attachment_requires_credential_for_required_auth_server() {
    let mut record = test_mcp_server_record("crm", mcp::McpServerStatus::Active);
    record.auth_policy = mcp::McpServerAuthPolicy::RequiredBearer;

    let error = mcp_api::mcp_tool_from_config_attachment(&mcp_config_attachment(), &record, None)
        .expect_err("missing credential must be rejected for required auth");

    assert_eq!(error.kind, api::AgentApiErrorKind::Rejected);
}

#[test]
fn prompt_report_ref_reads_prompt_provider_metadata() {
    let prompt_ref = BlobRef::from_bytes(b"prompt");
    let report_ref = BlobRef::from_bytes(b"prompt-report");
    let input = tools::prompts::prompt_source_instructions_context_input(
        prompt_ref,
        report_ref.clone(),
        "prompt instructions: instructions.md",
    );
    let entry = ContextEntry {
        entry_id: harness::ContextEntryId::new(1),
        key: Some(ContextEntryKey::new(format!(
            "{}.0000.project",
            tools::prompts::PROMPT_INSTRUCTIONS_CONTEXT_KEY_PREFIX
        ))),
        kind: input.kind,
        source: harness::ContextEntrySource::ContextEdit,
        content: input.content,
        preview: input.preview,
        origin: input.origin,
        provenance_ref: input.provenance_ref,
        token_estimate: input.token_estimate,
        supersedes: None,
    };
    let mut state = harness::CoreAgentState::new();
    state.context.entries = vec![entry];

    let active_entries = active_prompt_context_entries(&state);

    assert_eq!(active_entries.len(), 1);
    assert_eq!(active_entries[0].provenance_ref.as_ref(), Some(&report_ref));
}

#[test]
fn session_start_config_maps_reasoning_and_max_output_tokens() {
    let config = harness_session_config_from_api(
        api::SessionConfig {
            generation: Some(api::GenerationConfig {
                max_output_tokens: Some(2048),
                reasoning_effort: Some("high".to_owned()),
                tool_choice: None,
                parallel_tool_use: None,
                processing_tier: None,
            }),
            ..api::SessionConfig::default()
        },
        openai_model(),
    )
    .expect("map config");

    assert_eq!(config.generation.max_output_tokens, Some(2048));
    assert_eq!(config.generation.reasoning_effort.as_deref(), Some("high"));
}

#[test]
fn session_start_config_rejects_unknown_reasoning_effort() {
    let error = harness_session_config_from_api(
        api::SessionConfig {
            generation: Some(api::GenerationConfig {
                max_output_tokens: None,
                reasoning_effort: Some("hyper".to_owned()),
                tool_choice: None,
                parallel_tool_use: None,
                processing_tier: None,
            }),
            ..api::SessionConfig::default()
        },
        openai_model(),
    )
    .expect_err("unknown reasoning effort must be rejected");

    assert_eq!(error.kind, AgentApiErrorKind::InvalidRequest);
}

#[test]
fn session_start_config_maps_tool_choice_and_parallel_tool_use() {
    let config = harness_session_config_from_api(
        api::SessionConfig {
            generation: Some(api::GenerationConfig {
                max_output_tokens: None,
                reasoning_effort: None,
                tool_choice: Some(api::ToolChoice::Specific {
                    tool_id: "web_fetch".to_owned(),
                }),
                parallel_tool_use: Some(false),
                processing_tier: None,
            }),
            ..api::SessionConfig::default()
        },
        openai_model(),
    )
    .expect("map config");

    assert_eq!(
        config.generation.tool_choice,
        Some(harness::ToolChoice::Specific {
            tool_id: ToolId::new("web_fetch")
        })
    );
    assert_eq!(config.generation.parallel_tool_use, Some(false));
}

#[test]
fn session_start_config_maps_provider_triggered_compaction() {
    let config = harness_session_config_from_api(
        api::SessionConfig {
            context: Some(api::ContextConfig {
                input_limit_tokens: None,
                compaction: Some(api::CompactionPolicy::ProviderTriggered {
                    compact_threshold_tokens: Some(120_000),
                }),
            }),
            ..api::SessionConfig::default()
        },
        openai_model(),
    )
    .expect("map config");

    assert_eq!(
        config.context.compaction,
        Some(CompactionPolicy::ProviderTriggered {
            compact_threshold_tokens: Some(120_000)
        })
    );
}

#[test]
fn session_start_config_maps_provider_standalone_compaction() {
    let config = harness_session_config_from_api(
        api::SessionConfig {
            context: Some(api::ContextConfig {
                input_limit_tokens: None,
                compaction: Some(api::CompactionPolicy::ProviderStandalone {
                    compact_threshold_tokens: Some(120_000),
                    target_tokens: Some(80_000),
                }),
            }),
            ..api::SessionConfig::default()
        },
        openai_model(),
    )
    .expect("map config");

    assert_eq!(
        config.context.compaction,
        Some(CompactionPolicy::ProviderStandalone {
            compact_threshold_tokens: Some(120_000),
            target_tokens: Some(80_000),
        })
    );
}

#[test]
fn run_start_config_maps_model_and_generation_overrides() {
    let session_config =
        harness_session_config_from_api(api::SessionConfig::default(), openai_model())
            .expect("session config");
    let mut run_config = RunConfig::default();

    apply_run_start_config(
        &mut run_config,
        &session_config,
        Some(RunStartConfig {
            model: Some(ModelConfig {
                provider_id: "openai".to_owned(),
                api_kind: "openai:responses".to_owned(),
                model: "gpt-6.1-terra".to_owned(),
            }),
            generation: Some(api::GenerationConfig {
                max_output_tokens: Some(1024),
                reasoning_effort: Some("medium".to_owned()),
                tool_choice: None,
                parallel_tool_use: None,
                processing_tier: None,
            }),
            limits: None,
        }),
    )
    .expect("apply run config");

    assert_eq!(
        run_config
            .model_override
            .as_ref()
            .map(|model| model.model.as_str()),
        Some("gpt-6.1-terra")
    );
    assert_eq!(run_config.max_output_tokens, Some(1024));
    assert_eq!(run_config.reasoning_effort.as_deref(), Some("medium"));
    assert!(run_config.tool_choice.is_none());
}

#[test]
fn run_start_config_maps_tool_choice() {
    let session_config =
        harness_session_config_from_api(api::SessionConfig::default(), openai_model())
            .expect("session config");
    let mut run_config = RunConfig::default();

    apply_run_start_config(
        &mut run_config,
        &session_config,
        Some(RunStartConfig {
            model: None,
            generation: Some(api::GenerationConfig {
                max_output_tokens: None,
                reasoning_effort: None,
                tool_choice: Some(api::ToolChoice::RequiredAny),
                parallel_tool_use: None,
                processing_tier: None,
            }),
            limits: None,
        }),
    )
    .expect("apply run config");

    assert_eq!(
        run_config.tool_choice.expect("tool choice"),
        harness::ToolChoice::RequiredAny
    );
}

#[test]
fn run_start_without_overrides_keeps_session_defaults_out_of_run_config() {
    let mut session_config =
        harness_session_config_from_api(api::SessionConfig::default(), openai_model())
            .expect("session config");
    session_config.generation.max_output_tokens = Some(4096);
    session_config.generation.reasoning_effort = Some("high".to_owned());
    session_config.limits.max_turns = Some(12);

    let run_config = run_config_for_start(&session_config, None).expect("run config");

    assert_eq!(run_config, RunConfig::default());
}

#[test]
fn session_processing_tier_maps_all_openai_tiers() {
    for (tier, expected) in [
        (
            api::ModelProcessingTier::Standard,
            harness::ModelProcessingTier::Standard,
        ),
        (
            api::ModelProcessingTier::Fast,
            harness::ModelProcessingTier::Fast,
        ),
        (
            api::ModelProcessingTier::Flex,
            harness::ModelProcessingTier::Flex,
        ),
    ] {
        let config = harness_session_config_from_api(
            api::SessionConfig {
                generation: Some(api::GenerationConfig {
                    processing_tier: Some(tier),
                    ..api::GenerationConfig::default()
                }),
                ..api::SessionConfig::default()
            },
            openai_model(),
        )
        .expect("OpenAI session processing tier");
        assert_eq!(config.generation.processing_tier, Some(expected));
    }
}

#[test]
fn run_processing_tier_overrides_the_session_default() {
    let session_config = harness_session_config_from_api(
        api::SessionConfig {
            generation: Some(api::GenerationConfig {
                processing_tier: Some(api::ModelProcessingTier::Standard),
                ..api::GenerationConfig::default()
            }),
            ..api::SessionConfig::default()
        },
        openai_model(),
    )
    .expect("session config");

    let run_config = run_config_for_start(
        &session_config,
        Some(RunStartConfig {
            generation: Some(api::GenerationConfig {
                processing_tier: Some(api::ModelProcessingTier::Fast),
                ..api::GenerationConfig::default()
            }),
            ..RunStartConfig::default()
        }),
    )
    .expect("run processing tier override");

    assert_eq!(
        run_config.processing_tier,
        Some(harness::ModelProcessingTier::Fast)
    );
}

#[test]
fn session_processing_tier_rejects_compatible_custom_providers() {
    let mut model = openai_model();
    model.provider_id = "deepseek".to_owned();
    model.api_kind = ProviderApiKind::OpenAiCompletions;
    let error = harness_session_config_from_api(
        api::SessionConfig {
            generation: Some(api::GenerationConfig {
                processing_tier: Some(api::ModelProcessingTier::Fast),
                ..api::GenerationConfig::default()
            }),
            ..api::SessionConfig::default()
        },
        model,
    )
    .expect_err("custom providers must not inherit OpenAI billing tiers");

    assert_eq!(error.kind, AgentApiErrorKind::InvalidRequest);
}

#[test]
fn run_start_records_only_explicit_limit_overrides() {
    let mut session_config =
        harness_session_config_from_api(api::SessionConfig::default(), openai_model())
            .expect("session config");
    session_config.limits.max_turns = Some(12);

    let run_config = run_config_for_start(
        &session_config,
        Some(RunStartConfig {
            model: None,
            generation: None,
            limits: Some(api::RunLimitsConfig { max_turns: Some(4) }),
        }),
    )
    .expect("run config");

    assert_eq!(run_config.max_turns, Some(4));
}

#[test]
fn materialized_detached_input_is_not_a_caller_submission() {
    use harness::{CoreAgentEvent, RunEvent};
    let promise_id = harness::PromiseId::from_number(1);
    let id = promise_id.followup_submission_id();
    let run_id = RunId::new(1);
    let input = vec![test_user_message_input(BlobRef::from_bytes(b"result"))];
    let mut state = harness::CoreAgentState::new();
    let events = [
        CoreAgentEvent::Lifecycle(harness::CoreAgentLifecycleEvent::Opened {
            config: temporal_workflow::default_session_config(openai_model()),
        }),
        CoreAgentEvent::Run(RunEvent::Accepted(harness::AcceptedRunEvent {
            run_id,
            submission_id: Some(id.clone()),
            source: harness::RunSource::DetachedPromise {
                promise_id,
                status: harness::PromiseStatus::Resolved,
                payload_ref: None,
                error_ref: None,
            },
            run_config: Default::default(),
            model_facts: Default::default(),
            config_revision: 0,
            notify_on_terminal: vec![],
            requested_by: None,
        })),
        CoreAgentEvent::Run(RunEvent::Started { run_id }),
        CoreAgentEvent::Run(RunEvent::Prepared {
            run_id,
            input: input.clone(),
            model_facts: Default::default(),
        }),
    ];
    for (index, event) in events.into_iter().enumerate() {
        let seq = index as u64 + 1;
        harness::apply_event(
            &mut state,
            &harness::CoreAgentEntry {
                position: harness::session::SessionPosition {
                    seq: harness::EventSeq::new(seq),
                },
                observed_at_ms: seq,
                joins: Default::default(),
                event,
            },
        )
        .unwrap();
    }
    let source = harness::RunRequestSource::Input { input };
    assert!(matches!(
        existing_run_submission(&state, &id, &source, &RunConfig::default(), &[]),
        Some(ExistingRunSubmission::Reject)
    ));
}

#[test]
fn existing_run_submission_rejects_completed_duplicate_with_different_input() {
    let submission_id = SubmissionId::new("submit_retry");
    let run_config = RunConfig::default();
    let original_input = vec![test_user_message_input(BlobRef::from_bytes(b"original"))];
    let changed_input = vec![test_user_message_input(BlobRef::from_bytes(b"changed"))];
    let original_source = harness::RunRequestSource::Input {
        input: original_input.clone(),
    };
    let changed_source = harness::RunRequestSource::Input {
        input: changed_input,
    };
    let mut state = harness::CoreAgentState::new();
    state.runs.finished.push(harness::RunRecord {
        notify_on_terminal: Vec::new(),
        run_id: RunId::new(7),
        status: RunStatus::Completed,
        submission_id: Some(submission_id.clone()),
        submission_digest: harness::request_run_submission_digest(
            &original_source,
            &run_config,
            &[],
        ),
        source: harness::RunSource::Input {
            input: original_input,
        },
        first_seq: harness::EventSeq::new(1),
        terminal_seq: harness::EventSeq::new(1),
        accepted_at_ms: 1,
        started_at_ms: Some(1),
        finished_at_ms: 1,
        usage: None,
        output: None,
        failure: None,
    });

    assert!(matches!(
        existing_run_submission(&state, &submission_id, &changed_source, &run_config, &[]),
        Some(ExistingRunSubmission::Reject)
    ));
    let Some(ExistingRunSubmission::ReturnRun { run_id }) =
        existing_run_submission(&state, &submission_id, &original_source, &run_config, &[])
    else {
        panic!("identical duplicate should return existing completed run");
    };
    assert_eq!(run_id, RunId::new(7));
    assert!(matches!(
        existing_run_submission(
            &state,
            &submission_id,
            &original_source,
            &run_config,
            &[harness::RunTerminalNotifyIntent {
                holder_workflow_id: "controller-1".to_owned(),
                token: "changed-token".to_owned(),
            }],
        ),
        Some(ExistingRunSubmission::Reject)
    ));
}

#[test]
fn features_default_off_for_sessions() {
    // Secure by default: an empty config document grants nothing — no web
    // tools, no filesystem tools, no Fleet/timers.
    let config = harness_session_config_from_api(api::SessionConfig::default(), openai_model())
        .expect("map config");

    assert_eq!(config.features, harness::FeaturesConfig::default());
    assert!(config.features.web.is_none());
    assert!(config.features.vfs.is_none());
}

fn environments_feature(attachments: Vec<api::EnvironmentAttachment>) -> api::EnvironmentsFeature {
    api::EnvironmentsFeature {
        version: api::CURRENT_FEATURE_VERSION,
        selection: true,
        prompts: None,
        skills: None,
        environments: attachments,
    }
}

fn environment_attachment(id: Option<&str>, inherit: bool) -> api::EnvironmentAttachment {
    api::EnvironmentAttachment {
        environment_id: id.map(str::to_owned),
        inherit,
        default: false,
        access: api::EnvironmentAccess::Jobs,
        working_directory: Some("/srv".to_owned()),
    }
}

#[test]
fn environment_attachments_map_to_grants_and_reject_inherit_in_session_config() {
    let default_feature: api::EnvironmentsFeature =
        serde_json::from_value(serde_json::json!({})).expect("empty environment feature");
    assert!(!default_feature.selection);
    assert!(default_feature.environments.is_empty());

    let config = harness_session_config_from_api(
        api::SessionConfig {
            features: Some(api::FeaturesConfig {
                environments: Some(environments_feature(vec![environment_attachment(
                    Some("env_a"),
                    false,
                )])),
                ..api::FeaturesConfig::default()
            }),
            ..api::SessionConfig::default()
        },
        openai_model(),
    )
    .expect("map environment attachment");
    let environments = config.features.environments.expect("environment feature");
    assert!(environments.selection);
    assert_eq!(
        environments.tool_access(),
        Some(harness::EnvironmentAccess::Jobs)
    );
    assert_eq!(
        environments
            .attachment("env_a")
            .unwrap()
            .working_directory
            .as_deref(),
        Some("/srv")
    );

    for attachment in [
        environment_attachment(None, true),
        environment_attachment(Some("env_a"), true),
        environment_attachment(None, false),
    ] {
        let error = harness_session_config_from_api(
            api::SessionConfig {
                features: Some(api::FeaturesConfig {
                    environments: Some(environments_feature(vec![attachment])),
                    ..api::FeaturesConfig::default()
                }),
                ..api::SessionConfig::default()
            },
            openai_model(),
        )
        .expect_err("inherit and malformed attachments are rejected in session config");
        assert_eq!(error.kind, AgentApiErrorKind::InvalidRequest);
    }
}

#[test]
fn web_feature_grant_maps_search_and_fetch() {
    let config = harness_session_config_from_api(
        api::SessionConfig {
            features: Some(api::FeaturesConfig {
                web: Some(api::WebFeature {
                    version: api::CURRENT_FEATURE_VERSION,
                    fetch: Some(api::WebFetchFeature {}),
                    search: Some(api::WebSearchFeature {
                        allowed_domains: None,
                        blocked_domains: Vec::new(),
                    }),
                }),
                ..api::FeaturesConfig::default()
            }),
            ..api::SessionConfig::default()
        },
        openai_model(),
    )
    .expect("map config");
    config.validate().expect("valid web grant for OpenAI");

    let web = config.features.web.expect("web feature");
    assert!(web.search.is_some());
    assert!(web.fetch.is_some());
}

#[test]
fn web_search_rejects_explicit_enable_for_unsupported_api_kind() {
    let config = harness_session_config_from_api(
        api::SessionConfig {
            features: Some(api::FeaturesConfig {
                web: Some(api::WebFeature {
                    version: api::CURRENT_FEATURE_VERSION,
                    fetch: None,
                    search: Some(api::WebSearchFeature {
                        allowed_domains: None,
                        blocked_domains: Vec::new(),
                    }),
                }),
                ..api::FeaturesConfig::default()
            }),
            ..api::SessionConfig::default()
        },
        ModelSelection {
            api_kind: ProviderApiKind::OpenAiCompletions,
            provider_id: "openai".to_owned(),
            model: "gpt-test".to_owned(),
        },
    )
    .expect("map config");

    let error = config
        .validate()
        .expect_err("web search must reject OpenAI Completions");
    assert!(matches!(
        error,
        harness::DomainError::ProviderCompatibility(_)
    ));
}

#[test]
fn web_search_accepts_anthropic_messages() {
    let config = harness_session_config_from_api(
        api::SessionConfig {
            features: Some(api::FeaturesConfig {
                web: Some(api::WebFeature {
                    version: api::CURRENT_FEATURE_VERSION,
                    fetch: Some(api::WebFetchFeature {}),
                    search: Some(api::WebSearchFeature {
                        allowed_domains: Some(vec!["docs.anthropic.com".to_owned()]),
                        blocked_domains: Vec::new(),
                    }),
                }),
                ..api::FeaturesConfig::default()
            }),
            ..api::SessionConfig::default()
        },
        ModelSelection {
            api_kind: ProviderApiKind::AnthropicMessages,
            provider_id: "anthropic".to_owned(),
            model: "claude-test".to_owned(),
        },
    )
    .expect("map config");

    config
        .validate()
        .expect("Anthropic web tools are supported");
}

#[test]
fn vfs_attachments_derive_the_tool_surface() {
    fn vfs(workspaces: Vec<api::WorkspaceAttachment>) -> api::SessionConfig {
        api::SessionConfig {
            features: Some(api::FeaturesConfig {
                vfs: Some(api::VfsFeature {
                    working_directory: None,
                    version: api::CURRENT_FEATURE_VERSION,
                    workspaces,
                    prompts: None,
                    skills: None,
                }),
                ..api::FeaturesConfig::default()
            }),
            ..api::SessionConfig::default()
        }
    }
    fn attachment(path: &str, access: api::WorkspaceAccess) -> api::WorkspaceAttachment {
        api::WorkspaceAttachment {
            path: path.to_owned(),
            workspace_id: Some("ws_1".to_owned()),
            snapshot_ref: None,
            access,
        }
    }
    for (workspaces, expected) in [
        (vec![], None),
        (
            vec![attachment("/ref", api::WorkspaceAccess::Read)],
            Some(harness::WorkspaceAccess::Read),
        ),
        (
            vec![
                attachment("/ref", api::WorkspaceAccess::Read),
                attachment("/workspace", api::WorkspaceAccess::Edit),
            ],
            Some(harness::WorkspaceAccess::Edit),
        ),
    ] {
        let config =
            harness_session_config_from_api(vfs(workspaces), openai_model()).expect("map config");
        assert_eq!(
            config.features.vfs.expect("vfs feature").tool_access(),
            expected
        );
    }

    let both = api::WorkspaceAttachment {
        snapshot_ref: Some(format!("sha256:{}", "a".repeat(64))),
        ..attachment("/both", api::WorkspaceAccess::Read)
    };
    let neither = api::WorkspaceAttachment {
        workspace_id: None,
        ..attachment("/neither", api::WorkspaceAccess::Read)
    };
    for invalid in [both, neither] {
        let error = harness_session_config_from_api(vfs(vec![invalid]), openai_model())
            .expect_err("an attachment names exactly one resource");
        assert_eq!(error.kind, AgentApiErrorKind::InvalidRequest);
    }
}

#[test]
fn profile_and_session_grants_derive_vfs_transfer_tools() {
    for environments in [false, true] {
        for surface in [None, Some("none"), Some("read"), Some("edit")] {
            let mut features = serde_json::json!({});
            if let Some(surface) = surface {
                features["vfs"] = serde_json::json!({});
                if surface != "none" {
                    features["vfs"]["workspaces"] = serde_json::json!([
                        {"path":"/workspace","workspaceId":"ws_1","access":surface}
                    ]);
                }
            }
            if environments {
                // Selection and jobs are independent of transfer availability.
                features["environments"] = serde_json::json!({
                    "environments":[{"environmentId":"env_a","access":"edit"}]
                });
            }
            let profile: api::ProfileDocument =
                serde_json::from_value(serde_json::json!({"config": {"features": features}}))
                    .unwrap();
            let config =
                harness_session_config_from_api(profile.config.unwrap(), openai_model()).unwrap();
            let toolset_config =
                GatewayAgentApi::session_toolset_config(&config, environments, false);
            let registered = tools::toolset::register_toolset(&toolset_config).unwrap();
            for (id, expected) in [
                (
                    "vfs.materialize",
                    environments && matches!(surface, Some("read" | "edit")),
                ),
                ("vfs.capture", environments && surface == Some("edit")),
            ] {
                assert_eq!(
                    registered.tools.contains_key(&ToolId::new(id)),
                    expected,
                    "surface={surface:?}, environments={environments}, tool={id}"
                );
            }
            assert!(
                !registered
                    .tools
                    .contains_key(&ToolId::new("env.vfs_materialize"))
            );
            assert!(
                !registered
                    .tools
                    .contains_key(&ToolId::new("env.vfs_capture"))
            );
            for api_kind in [
                ProviderApiKind::OpenAiResponses,
                ProviderApiKind::AnthropicMessages,
                ProviderApiKind::OpenAiCompletions,
            ] {
                let visible = tools::runtime::ToolCatalog::from_registrations(
                    &registered.tools,
                    &tools::runtime::ToolTarget::api_kind(api_kind),
                )
                .unwrap();
                for (name, id) in [
                    ("vfs_materialize", "vfs.materialize"),
                    ("vfs_capture", "vfs.capture"),
                ] {
                    assert_eq!(
                        visible.get(&ToolName::new(name)).is_some(),
                        registered.tools.contains_key(&ToolId::new(id))
                    );
                    if let Some(binding) = visible.get(&ToolName::new(name)) {
                        assert_eq!(binding.logical_id, id);
                    }
                }
            }
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn context_entry_input_from_api_stores_text_as_user_message() {
    let store = harness::storage::InMemoryBlobStore::new();

    let entry = context_entry_input_from_api(
        &store,
        &InputItem::Text {
            provenance_ref: None,
            origin: None,
            text: " [support] Alice (12:01): hi ".to_owned(),
        },
    )
    .await
    .expect("entry");

    assert_eq!(
        entry.kind,
        harness::ContextEntryKind::Message {
            role: harness::ContextMessageRole::User,
        }
    );
    assert_eq!(entry.content.media_type.as_deref(), Some("text/plain"));
    assert_eq!(
        store
            .read_text(&entry.content.content_ref)
            .await
            .expect("stored text"),
        "[support] Alice (12:01): hi"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn context_entry_input_from_api_rejects_empty_text() {
    let store = harness::storage::InMemoryBlobStore::new();

    let error = context_entry_input_from_api(
        &store,
        &InputItem::Text {
            provenance_ref: None,
            origin: None,
            text: "   ".to_owned(),
        },
    )
    .await
    .expect_err("empty text must be rejected");

    assert_eq!(error.kind, AgentApiErrorKind::InvalidRequest);
}

#[tokio::test(flavor = "current_thread")]
async fn context_entry_input_from_api_stores_catalog_with_its_title() {
    let store = harness::storage::InMemoryBlobStore::new();

    let entry = context_entry_input_from_api(
        &store,
        &InputItem::Catalog {
            title: " Bot directory ".to_owned(),
            text: "- infra: accepts events addressed by you\n".to_owned(),
        },
    )
    .await
    .expect("entry");

    assert_eq!(
        entry.kind,
        harness::ContextEntryKind::Catalog {
            title: "Bot directory".to_owned(),
        }
    );
    assert_eq!(entry.preview.as_deref(), Some("Bot directory"));
    assert_eq!(
        store
            .read_text(&entry.content.content_ref)
            .await
            .expect("stored text"),
        "- infra: accepts events addressed by you"
    );

    let error = context_entry_input_from_api(
        &store,
        &InputItem::Catalog {
            title: "  ".to_owned(),
            text: "x".to_owned(),
        },
    )
    .await
    .expect_err("a catalog needs a title");
    assert_eq!(error.kind, AgentApiErrorKind::InvalidRequest);
}

#[tokio::test(flavor = "current_thread")]
async fn run_input_from_api_rejects_catalog_items() {
    let store = harness::storage::InMemoryBlobStore::new();

    let error = run_input_from_api(
        &store,
        &[InputItem::Catalog {
            title: "Bot directory".to_owned(),
            text: "- infra".to_owned(),
        }],
    )
    .await
    .expect_err("catalogs are context, not run input");

    assert_eq!(error.kind, AgentApiErrorKind::InvalidRequest);
}

#[tokio::test(flavor = "current_thread")]
async fn context_entry_input_from_api_preserves_text_ref() {
    let store = harness::storage::InMemoryBlobStore::new();
    let blob_ref = store.insert_text("buffered room chatter").await;

    let entry = context_entry_input_from_api(
        &store,
        &InputItem::TextRef {
            provenance_ref: None,
            origin: None,
            blob_ref: blob_ref.as_str().to_owned(),
        },
    )
    .await
    .expect("entry");

    assert_eq!(entry.content.content_ref, blob_ref);
}

#[tokio::test(flavor = "current_thread")]
async fn run_input_from_api_maps_image_media_to_user_message_entry() {
    let store = harness::storage::InMemoryBlobStore::new();
    let blob_ref = store
        .put_bytes(vec![0x89, 0x50, 0x4e, 0x47])
        .await
        .expect("store image");

    let input = run_input_from_api(
        &store,
        &[
            InputItem::Text {
                provenance_ref: None,
                origin: None,
                text: "what is this?".to_owned(),
            },
            InputItem::Media {
                origin: None,
                blob_ref: blob_ref.as_str().to_owned(),
                mime: "image/png".to_owned(),
                kind: api::MediaKind::Image,
                name: Some("photo.png".to_owned()),
            },
        ],
    )
    .await
    .expect("input");

    assert_eq!(input.len(), 2);
    let media = &input[1];
    assert_eq!(
        media.kind,
        harness::ContextEntryKind::Message {
            role: harness::ContextMessageRole::User,
        }
    );
    assert_eq!(media.content.content_ref, blob_ref);
    assert_eq!(media.content.media_type.as_deref(), Some("image/png"));
    assert_eq!(media.preview.as_deref(), Some("[image: photo.png]"));
}

#[tokio::test(flavor = "current_thread")]
async fn run_input_from_api_maps_document_media_to_user_message_entry() {
    let store = harness::storage::InMemoryBlobStore::new();
    let pdf_ref = store
        .put_bytes(b"%PDF-1.4 fake".to_vec())
        .await
        .expect("store pdf");
    let md_ref = store
        .put_bytes(b"# Notes".to_vec())
        .await
        .expect("store markdown");

    let input = run_input_from_api(
        &store,
        &[
            InputItem::Media {
                origin: None,
                blob_ref: pdf_ref.as_str().to_owned(),
                mime: "application/pdf".to_owned(),
                kind: api::MediaKind::Document,
                name: Some("offer.pdf".to_owned()),
            },
            InputItem::Media {
                origin: None,
                blob_ref: md_ref.as_str().to_owned(),
                mime: "text/markdown".to_owned(),
                kind: api::MediaKind::Document,
                name: Some("notes.md".to_owned()),
            },
        ],
    )
    .await
    .expect("input");

    assert_eq!(input.len(), 2);
    assert_eq!(
        input[0].content.media_type.as_deref(),
        Some("application/pdf")
    );
    assert_eq!(input[0].preview.as_deref(), Some("[document: offer.pdf]"));
    assert_eq!(
        input[1].content.media_type.as_deref(),
        Some("text/markdown")
    );
    assert_eq!(input[1].preview.as_deref(), Some("[document: notes.md]"));
}

#[tokio::test(flavor = "current_thread")]
async fn run_input_from_api_bounds_media_names() {
    let store = harness::storage::InMemoryBlobStore::new();
    let blob_ref = store.put_bytes(b"png".to_vec()).await.unwrap();
    let input = |name: String| {
        vec![InputItem::Media {
            origin: None,
            blob_ref: blob_ref.as_str().to_owned(),
            mime: "image/png".to_owned(),
            kind: api::MediaKind::Image,
            name: Some(name),
        }]
    };
    run_input_from_api(&store, &input("é".repeat(256)))
        .await
        .expect("a name at the limit");
    let error = run_input_from_api(&store, &input("é".repeat(257)))
        .await
        .expect_err("a longer name");
    assert_eq!(error.kind, AgentApiErrorKind::InvalidRequest);
}

#[tokio::test(flavor = "current_thread")]
async fn run_input_from_api_rejects_unsupported_document_media() {
    let store = harness::storage::InMemoryBlobStore::new();
    let blob_ref = store.put_bytes(vec![1, 2, 3]).await.expect("store blob");

    let docx = run_input_from_api(
        &store,
        &[InputItem::Media {
            origin: None,
            blob_ref: blob_ref.as_str().to_owned(),
            mime: "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
                .to_owned(),
            kind: api::MediaKind::Document,
            name: None,
        }],
    )
    .await
    .expect_err("docx must be rejected");
    assert_eq!(docx.kind, AgentApiErrorKind::InvalidRequest);

    // Text documents must decode as UTF-8 at admission.
    let binary_ref = store
        .put_bytes(vec![0xff, 0xfe, 0x00])
        .await
        .expect("store binary blob");
    let binary = run_input_from_api(
        &store,
        &[InputItem::Media {
            origin: None,
            blob_ref: binary_ref.as_str().to_owned(),
            mime: "text/plain".to_owned(),
            kind: api::MediaKind::Document,
            name: None,
        }],
    )
    .await
    .expect_err("non-UTF-8 text document must be rejected");
    assert_eq!(binary.kind, AgentApiErrorKind::InvalidRequest);
}

#[tokio::test(flavor = "current_thread")]
async fn run_input_from_api_rejects_unprepared_audio() {
    let store = harness::storage::InMemoryBlobStore::new();
    let blob_ref = store
        .put_bytes(b"OggS fake voice note".to_vec())
        .await
        .expect("store audio");

    let item = InputItem::Media {
        origin: None,
        blob_ref: blob_ref.to_string(),
        mime: "audio/ogg".into(),
        kind: api::MediaKind::Audio,
        name: Some("voice.ogg".into()),
    };
    let run_error = run_input_from_api(&store, std::slice::from_ref(&item))
        .await
        .expect_err("audio requires transcription");
    let append_error = context_entry_input_from_api(&store, &item)
        .await
        .expect_err("context audio requires transcription");
    assert_eq!(run_error.kind, AgentApiErrorKind::InvalidRequest);
    assert_eq!(append_error, run_error);
}

#[tokio::test(flavor = "current_thread")]
async fn run_input_from_api_rejects_unsupported_media() {
    let store = harness::storage::InMemoryBlobStore::new();
    let blob_ref = store.put_bytes(vec![1, 2, 3]).await.expect("store blob");

    let bad_mime = run_input_from_api(
        &store,
        &[InputItem::Media {
            origin: None,
            blob_ref: blob_ref.as_str().to_owned(),
            mime: "image/tiff".to_owned(),
            kind: api::MediaKind::Image,
            name: None,
        }],
    )
    .await
    .expect_err("unsupported image mime must be rejected");
    assert_eq!(bad_mime.kind, AgentApiErrorKind::InvalidRequest);
}

#[tokio::test(flavor = "current_thread")]
async fn context_entry_input_from_api_accepts_media() {
    let store = harness::storage::InMemoryBlobStore::new();
    let blob_ref = store.put_bytes(vec![1, 2, 3]).await.expect("store blob");

    let entry = context_entry_input_from_api(
        &store,
        &InputItem::Media {
            origin: None,
            blob_ref: blob_ref.as_str().to_owned(),
            mime: "image/png".to_owned(),
            kind: api::MediaKind::Image,
            name: None,
        },
    )
    .await
    .expect("session/context/append should accept supported media");

    assert_eq!(
        entry.kind,
        harness::ContextEntryKind::Message {
            role: harness::ContextMessageRole::User,
        }
    );
    assert_eq!(entry.content.content_ref, blob_ref);
    assert_eq!(entry.content.media_type.as_deref(), Some("image/png"));
    assert_eq!(entry.preview.as_deref(), Some("[image]"));
}

#[tokio::test(flavor = "current_thread")]
async fn run_input_from_api_preserves_single_text_ref() {
    let store = harness::storage::InMemoryBlobStore::new();
    let blob_ref = store.insert_text("hello from cas").await;

    let input = run_input_from_api(
        &store,
        &[InputItem::TextRef {
            provenance_ref: None,
            origin: None,
            blob_ref: blob_ref.as_str().to_owned(),
        }],
    )
    .await
    .expect("input");

    assert_eq!(input.len(), 1);
    assert_eq!(input[0].content.content_ref, blob_ref);
    assert_eq!(
        input[0].kind,
        harness::ContextEntryKind::Message {
            role: harness::ContextMessageRole::User,
        }
    );
}

#[tokio::test(flavor = "current_thread")]
async fn run_input_from_api_stores_text_and_preserves_refs() {
    let store = harness::storage::InMemoryBlobStore::new();
    let blob_ref = store.insert_text(" second ").await;

    let input = run_input_from_api(
        &store,
        &[
            InputItem::Text {
                provenance_ref: None,
                origin: None,
                text: " first ".to_owned(),
            },
            InputItem::TextRef {
                provenance_ref: None,
                origin: None,
                blob_ref: blob_ref.as_str().to_owned(),
            },
        ],
    )
    .await
    .expect("input");

    assert_eq!(input.len(), 2);
    assert_ne!(input[0].content.content_ref, blob_ref);
    assert_eq!(input[1].content.content_ref, blob_ref);
    assert_eq!(
        store
            .read_text(&input[0].content.content_ref)
            .await
            .expect("stored input"),
        "first"
    );
}

fn config_with_limit(input_limit_tokens: Option<u32>) -> harness::SessionConfig {
    harness_session_config_from_api(
        api::SessionConfig {
            context: Some(api::ContextConfig {
                input_limit_tokens,
                compaction: None,
            }),
            ..api::SessionConfig::default()
        },
        openai_model(),
    )
    .expect("map config")
}

/// Input whose entries carry the given text sizes, as admission stored them.
async fn text_input(
    store: &harness::storage::InMemoryBlobStore,
    sizes: &[usize],
) -> Vec<ContextEntryInput> {
    let items: Vec<_> = sizes
        .iter()
        .map(|size| InputItem::Text {
            provenance_ref: None,
            origin: None,
            text: "x".repeat(*size),
        })
        .collect();
    run_input_from_api(store, &items).await.expect("input")
}

#[tokio::test(flavor = "current_thread")]
async fn oversized_text_is_refused_against_the_documents_limit() {
    let store = harness::storage::InMemoryBlobStore::new();
    let config = config_with_limit(Some(1_000));
    let no_lookup = async { panic!("a declared limit needs no lookup") };
    let input = text_input(&store, &[4_000]).await;
    refuse_oversized_text(&store, &input, &config, &config.model, no_lookup)
        .await
        .expect("exactly the window fits");

    let input = text_input(&store, &[4_001]).await;
    let error = refuse_oversized_text(&store, &input, &config, &config.model, async { None })
        .await
        .expect_err("over the window");
    assert_eq!(error.kind, api::AgentApiErrorKind::InvalidRequest);
    assert!(error.message.contains("about 1001 tokens"));
    assert!(error.message.contains("window of 1000 tokens"));
}

/// Together they overflow, but compaction can still rescue them a chunk at a time.
#[tokio::test(flavor = "current_thread")]
async fn each_text_entry_is_judged_alone() {
    let store = harness::storage::InMemoryBlobStore::new();
    let config = config_with_limit(Some(1_000));
    let input = text_input(&store, &[3_000, 3_000, 3_000]).await;
    refuse_oversized_text(&store, &input, &config, &config.model, async { None })
        .await
        .expect("each entry fits");

    let input = text_input(&store, &[3_000, 5_000, 3_000]).await;
    refuse_oversized_text(&store, &input, &config, &config.model, async { None })
        .await
        .expect_err("the second does not");
}

#[tokio::test(flavor = "current_thread")]
async fn the_reported_limit_is_read_only_for_large_text() {
    let store = harness::storage::InMemoryBlobStore::new();
    let config = config_with_limit(None);
    let window = 200_000;
    let small = text_input(&store, &[60_000]).await;
    refuse_oversized_text(&store, &small, &config, &config.model, async {
        panic!("short text needs no lookup")
    })
    .await
    .expect("short text");

    let large = text_input(&store, &[4 * window + 1]).await;
    let error = refuse_oversized_text(&store, &large, &config, &config.model, async {
        Some(window as u32)
    })
    .await
    .expect_err("over the reported window");
    assert_eq!(error.kind, api::AgentApiErrorKind::InvalidRequest);

    refuse_oversized_text(&store, &large, &config, &config.model, async { None })
        .await
        .expect("an unknown limit refuses nothing");
}

/// A document's limit says nothing about the model a run overrides it with.
#[tokio::test(flavor = "current_thread")]
async fn a_declared_limit_does_not_cover_an_override_model() {
    let store = harness::storage::InMemoryBlobStore::new();
    let config = config_with_limit(Some(1_000));
    let other = harness::ModelSelection {
        model: "another-model".into(),
        ..config.model.clone()
    };
    let input = text_input(&store, &[8_000]).await;
    refuse_oversized_text(&store, &input, &config, &other, async { None })
        .await
        .expect("no limit is known for the other model");
}

#[tokio::test(flavor = "current_thread")]
async fn text_documents_count_as_text_and_binary_media_does_not() {
    let store = harness::storage::InMemoryBlobStore::new();
    let config = config_with_limit(Some(1_000));
    let bytes = "x".repeat(8_000);
    let blob_ref = store.insert_text(&bytes).await;
    let media = |mime: &str, kind| InputItem::Media {
        origin: None,
        blob_ref: blob_ref.as_str().to_owned(),
        mime: mime.to_owned(),
        kind,
        name: None,
    };

    let input = run_input_from_api(&store, &[media("text/markdown", MediaKind::Document)])
        .await
        .expect("input");
    refuse_oversized_text(&store, &input, &config, &config.model, async { None })
        .await
        .expect_err("a text document reaches the model as text");

    let input = run_input_from_api(
        &store,
        &[
            media("application/pdf", MediaKind::Document),
            media("image/png", MediaKind::Image),
        ],
    )
    .await
    .expect("input");
    refuse_oversized_text(&store, &input, &config, &config.model, async { None })
        .await
        .expect("bytes say little about what a PDF or image costs");
}

#[tokio::test(flavor = "current_thread")]
async fn blob_api_helpers_put_get_and_check_many() {
    let store = harness::storage::InMemoryBlobStore::new();

    let put = put_blobs(
        &store,
        BlobPutParams {
            blobs: vec![
                BlobPutItem {
                    bytes_base64: BASE64.encode(b"hello"),
                },
                BlobPutItem {
                    bytes_base64: BASE64.encode(b"world"),
                },
            ],
        },
    )
    .await
    .expect("put blobs");
    assert_eq!(put.blobs.len(), 2);
    assert_eq!(put.blobs[0].bytes, 5);

    let has = has_blobs(
        &store,
        BlobHasParams {
            blob_refs: vec![
                put.blobs[0].blob_ref.clone(),
                BlobRef::from_bytes(b"missing").as_str().to_owned(),
            ],
        },
    )
    .await
    .expect("has blobs");
    assert_eq!(
        has.blobs.iter().map(|item| item.exists).collect::<Vec<_>>(),
        vec![true, false]
    );

    let reference = BlobRef::parse(&put.blobs[1].blob_ref).unwrap();
    let read = store.read_bytes(&reference).await.expect("read blob");
    assert_eq!(read, b"world");
}

#[tokio::test(flavor = "current_thread")]
async fn vfs_snapshot_api_helpers_commit_and_read_manifest() {
    let store = harness::storage::InMemoryBlobStore::new();
    let snapshot = vfs::create_inline_snapshot(
        &store,
        None,
        vfs::CreateInlineSnapshotRequest::new(vec![
            vfs::InlineFile::new("README.md", b"hello\n".to_vec()).unwrap(),
        ]),
    )
    .await
    .expect("create snapshot");
    let manifest = serde_json::to_value(snapshot.manifest).expect("manifest json");

    let committed = commit_vfs_snapshot(
        &store,
        None,
        VfsSnapshotCommitParams {
            manifest: manifest.clone(),
        },
    )
    .await
    .expect("commit snapshot");
    assert_eq!(committed.files, 1);
    assert_eq!(committed.bytes, 6);

    let read = read_vfs_snapshot(
        &store,
        VfsSnapshotReadParams {
            snapshot_ref: committed.snapshot_ref,
        },
    )
    .await
    .expect("read snapshot");
    assert_eq!(read.manifest, manifest);
}

#[tokio::test(flavor = "current_thread")]
async fn vfs_snapshot_commit_rejects_missing_file_blob_refs() {
    let store = harness::storage::InMemoryBlobStore::new();
    let missing_ref = BlobRef::from_bytes(b"missing");
    let manifest = vfs::VfsSnapshotManifest {
        schema_version: vfs::VFS_SNAPSHOT_SCHEMA_VERSION.to_owned(),
        root: vfs::VfsDirectory {
            entries: BTreeMap::from([(
                "missing.txt".to_owned(),
                vfs::VfsEntry::File(vfs::VfsFile {
                    blob_ref: missing_ref,
                    size_bytes: 7,
                    media_type: None,
                    executable: false,
                }),
            )]),
        },
        totals: vfs::VfsTotals { files: 1, bytes: 7 },
    };

    let error = commit_vfs_snapshot(
        &store,
        None,
        VfsSnapshotCommitParams {
            manifest: serde_json::to_value(manifest).expect("manifest json"),
        },
    )
    .await
    .expect_err("missing blob should fail");
    assert_eq!(error.kind, AgentApiErrorKind::InvalidRequest);
    assert!(error.message.contains("missing blob"));
}

/// Records each batched `retain_blobs` call; per-blob checks are counted too.
struct RetainCountingStore {
    inner: harness::storage::InMemoryBlobStore,
    batches: std::sync::Mutex<Vec<usize>>,
    single_checks: std::sync::atomic::AtomicUsize,
}

#[async_trait::async_trait]
impl BlobStore for RetainCountingStore {
    async fn put_bytes(&self, bytes: Vec<u8>) -> Result<BlobRef, BlobStoreError> {
        self.inner.put_bytes(bytes).await
    }

    async fn read_bytes(&self, blob_ref: &BlobRef) -> Result<Vec<u8>, BlobStoreError> {
        self.inner.read_bytes(blob_ref).await
    }

    async fn has_blob(&self, blob_ref: &BlobRef) -> Result<bool, BlobStoreError> {
        self.inner.has_blob(blob_ref).await
    }

    async fn stat_blob(
        &self,
        blob_ref: &BlobRef,
    ) -> Result<harness::storage::BlobInfo, BlobStoreError> {
        self.single_checks
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.inner.stat_blob(blob_ref).await
    }

    async fn retain_blob(&self, blob_ref: &BlobRef) -> Result<(), BlobStoreError> {
        self.single_checks
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.inner.retain_blob(blob_ref).await
    }

    async fn retain_blobs(&self, blob_refs: &[BlobRef]) -> Result<Vec<u64>, BlobStoreError> {
        self.batches.lock().unwrap().push(blob_refs.len());
        self.inner.retain_blobs(blob_refs).await
    }
}

fn manifest_of(files: Vec<(String, BlobRef, u64)>) -> vfs::VfsSnapshotManifest {
    let totals = vfs::VfsTotals {
        files: files.len() as u64,
        bytes: files.iter().map(|(_, _, size)| size).sum(),
    };
    vfs::VfsSnapshotManifest {
        schema_version: vfs::VFS_SNAPSHOT_SCHEMA_VERSION.to_owned(),
        root: vfs::VfsDirectory {
            entries: files
                .into_iter()
                .map(|(name, blob_ref, size_bytes)| {
                    (
                        name,
                        vfs::VfsEntry::File(vfs::VfsFile {
                            blob_ref,
                            size_bytes,
                            media_type: None,
                            executable: false,
                        }),
                    )
                })
                .collect(),
        },
        totals,
    }
}

#[tokio::test(flavor = "current_thread")]
async fn vfs_snapshot_commit_checks_all_file_blobs_in_one_store_call() {
    let store = RetainCountingStore {
        inner: harness::storage::InMemoryBlobStore::new(),
        batches: Default::default(),
        single_checks: Default::default(),
    };
    let mut files = Vec::new();
    for index in 0..200 {
        let bytes = format!("file {index}").into_bytes();
        let size = bytes.len() as u64;
        let blob_ref = store.put_bytes(bytes).await.expect("put blob");
        files.push((format!("file-{index:03}.py"), blob_ref, size));
    }

    let response = commit_vfs_snapshot(
        &store,
        None,
        VfsSnapshotCommitParams {
            manifest: serde_json::to_value(manifest_of(files.clone())).expect("manifest json"),
        },
    )
    .await
    .expect("commit many files");
    assert_eq!(response.files, 200);
    assert_eq!(*store.batches.lock().unwrap(), vec![200]);
    assert_eq!(
        store
            .single_checks
            .load(std::sync::atomic::Ordering::SeqCst),
        0,
        "file blobs were checked one at a time"
    );

    // One wrong size among many still refuses the whole commit.
    files[123].2 += 1;
    let error = commit_vfs_snapshot(
        &store,
        None,
        VfsSnapshotCommitParams {
            manifest: serde_json::to_value(manifest_of(files)).expect("manifest json"),
        },
    )
    .await
    .expect_err("a wrong size should fail");
    assert_eq!(error.kind, AgentApiErrorKind::InvalidRequest);
}

#[tokio::test(flavor = "current_thread")]
async fn vfs_snapshot_commit_renews_the_grace_of_its_files() {
    use std::sync::atomic::{AtomicU64, Ordering};
    let now = std::sync::Arc::new(AtomicU64::new(1_000));
    let clock = now.clone();
    let store = harness::storage::InMemoryBlobStore::with_clock(std::sync::Arc::new(move || {
        clock.load(Ordering::SeqCst)
    }));
    let staged = store
        .put_bytes(b"staged early".to_vec())
        .await
        .expect("put");
    assert_eq!(store.touched_at_ms(&staged), Some(1_000));

    // A long upload: the file was staged well before the manifest names it.
    now.store(9_000, Ordering::SeqCst);
    commit_vfs_snapshot(
        &store,
        None,
        VfsSnapshotCommitParams {
            manifest: serde_json::to_value(manifest_of(vec![(
                "early.txt".to_owned(),
                staged.clone(),
                12,
            )]))
            .expect("manifest json"),
        },
    )
    .await
    .expect("commit");
    assert_eq!(store.touched_at_ms(&staged), Some(9_000));
}

fn failure(kind: AgentAdmissionFailureKind) -> AgentAdmissionFailure {
    AgentAdmissionFailure {
        preparation_error: None,
        submission_id: Some(SubmissionId::new("submit_test")),
        correlation_token: None,
        kind,
        message: "admission failed".to_owned(),
        rejection: None,
    }
}

fn openai_model() -> ModelSelection {
    ModelSelection {
        api_kind: ProviderApiKind::OpenAiResponses,
        provider_id: "openai".to_owned(),
        model: "gpt-6.2-sol".to_owned(),
    }
}

fn test_user_message_input(content_ref: BlobRef) -> ContextEntryInput {
    ContextEntryInput {
        kind: harness::ContextEntryKind::Message {
            role: harness::ContextMessageRole::User,
        },
        content: harness::ContentRef::text(content_ref),
        preview: None,
        origin: None,
        provenance_ref: None,
        token_estimate: None,
    }
}

fn test_skill_catalog(_catalog_ref: &BlobRef, skills: Vec<SkillMetadata>) -> SkillCatalogSnapshot {
    SkillCatalogSnapshot::new(skills, Vec::new())
}

fn test_skill_metadata(skill_id: &str, name: &str, enabled: bool) -> SkillMetadata {
    let snapshot_ref = BlobRef::from_bytes(b"skills-snapshot");
    test_skill_metadata_with_snapshot(skill_id, name, enabled, snapshot_ref)
}

fn test_skill_metadata_with_snapshot(
    skill_id: &str,
    name: &str,
    enabled: bool,
    snapshot_ref: BlobRef,
) -> SkillMetadata {
    SkillMetadata {
        skill_id: tools::skills::SkillId::new(skill_id),
        name: name.to_owned(),
        description: format!("Use when testing {name}."),
        short_description: Some(format!("{name} skill")),
        source: tools::skills::SkillSource::Snapshot {
            root_id: "system".to_owned(),
            snapshot_ref: snapshot_ref.clone(),
        },
        scope: tools::skills::SkillScope::Global,
        enabled,
        trust: tools::skills::SkillTrustLevel::System,
        interface: None,
        dependencies: tools::skills::SkillDependencies::default(),
        location: SkillLocation::AttachedSnapshot {
            source_snapshot_ref: snapshot_ref,
            source_attachment_path: VfsPath::parse("/skills/system").unwrap(),
            skill_dir_path: VfsPath::parse(format!("/skills/system/{name}")).unwrap(),
            skill_doc_path: VfsPath::parse(format!("/skills/system/{name}/SKILL.md")).unwrap(),
        },
    }
}

fn test_mcp_server_record(server_id: &str, status: mcp::McpServerStatus) -> mcp::McpServerRecord {
    test_mcp_server_put(server_id, status).into_record()
}

fn test_mcp_server_put(server_id: &str, status: mcp::McpServerStatus) -> mcp::PutMcpServerRecord {
    mcp::PutMcpServerRecord {
        server_id: mcp::McpServerId::new(server_id),
        display_name: Some(format!("{server_id} MCP")),
        server_url: format!("https://{server_id}.example.com/mcp"),
        transport: mcp::RemoteMcpTransport::StreamableHttp,
        default_server_label: server_id.to_owned(),
        description: None,
        allowed_tools: None,
        execution: mcp::McpExecution::Provider,
        exposure: mcp::McpExposure::Inject,
        approval: mcp::McpApprovalPolicy::Never,
        defer_loading: None,
        allow_private_network: false,
        auth_policy: mcp::McpServerAuthPolicy::None,
        credential_id: None,
        credential_vault_id: None,
        headers: Default::default(),
        status,
        now_ms: 1,
    }
}

#[test]
fn a_deleted_server_takes_only_its_own_vault_login_with_it() {
    let own = uuid::Uuid::from_u128(1);
    let shared = uuid::Uuid::from_u128(2);
    let credential_id = credentials::CredentialId::new("cred_x");
    let server_with = |vault_id: Option<uuid::Uuid>| {
        let mut server = test_mcp_server_record("tracker", mcp::McpServerStatus::Active);
        server.credential_id = vault_id.map(|_| credential_id.clone());
        server.credential_vault_id = vault_id;
        server
    };
    assert_eq!(
        mcp_api::own_vault_mcp_credential(&server_with(Some(own)), own),
        Some(&credential_id)
    );
    // The same id in a shared vault names another credential than the own
    // vault's; it is never looked up in the own vault.
    assert_eq!(
        mcp_api::own_vault_mcp_credential(&server_with(Some(shared)), own),
        None
    );
    assert_eq!(
        mcp_api::own_vault_mcp_credential(&server_with(None), own),
        None
    );
}

/// A token set the Platform obtained for an MCP server, as it hands it over.
fn token_set_params() -> api::CredentialCreateParams {
    serde_json::from_value(serde_json::json!({
        "vault": "6f9619ff-8b86-4011-b42d-00cf4fc964ff",
        "credentialId": "cred_crm",
        "providerId": "mcp:crm",
        "secret": "access-1",
        "displayName": "CRM",
        "scopes": ["tools.read"],
        "audience": "https://crm.example.com/mcp",
        "expiresAtMs": 60_000,
        "oauth": {
            "kind": "mcp",
            "refreshToken": "refresh-1",
            "tokenEndpoint": "https://as.example.com/token",
            "authorizationEndpoint": "https://as.example.com/authorize",
            "clientId": "client-1",
            "clientSecret": "client-secret-1",
            "issuer": "https://as.example.com",
            "scopesSupported": ["tools.read", "offline_access"]
        }
    }))
    .expect("token set params")
}

/// The draft of a create, as the gateway validates it for a caller.
async fn create_draft(
    params: api::CredentialCreateParams,
) -> Result<credentials_api::CredentialDraft, AgentApiError> {
    crate::gateway::request_context::with_request_context(
        crate::gateway::request_context::RequestContext::local(api::AccessScope::Deployment),
        async move { credentials_api::credential_create_draft(params, 4_000) },
    )
    .await
}

#[tokio::test(flavor = "current_thread")]
async fn a_token_set_seals_every_value_and_keeps_renewal_settings_under_the_credential_id() {
    let draft = create_draft(token_set_params())
        .await
        .expect("valid token set");

    let access = draft.secret.as_ref().expect("the access token");
    assert_eq!(
        access.secret_kind,
        credentials::SECRET_KIND_OAUTH_ACCESS_TOKEN
    );
    assert_eq!(access.value.expose(), "access-1");
    let credential = &draft.credential;
    assert_eq!(
        credential.provider_kind,
        credentials::CredentialProviderKind::McpOAuth
    );
    assert_eq!(credential.provider_id, "mcp:crm");
    assert_eq!(credential.expires_at_ms, Some(60_000));
    assert_eq!(
        credential.access_token_secret.as_ref(),
        Some(&access.secret_id)
    );

    let oauth = draft.oauth.as_ref().expect("renewal settings");
    let refresh = oauth.refresh_secret.as_ref().expect("the refresh token");
    assert_eq!(
        refresh.secret_kind,
        credentials::SECRET_KIND_OAUTH_REFRESH_TOKEN
    );
    assert_eq!(refresh.value.expose(), "refresh-1");
    assert_eq!(
        credential.refresh_token_secret.as_ref(),
        Some(&refresh.secret_id)
    );
    let client_secret = oauth.client_secret.as_ref().expect("the client secret");
    assert_eq!(
        client_secret.secret_kind,
        credentials::SECRET_KIND_OAUTH_CLIENT_SECRET
    );

    let client = &oauth.client;
    assert_eq!(client.client_id.as_str(), "cred_crm");
    assert_eq!(credential.oauth_client.as_ref(), Some(&client.client_id));
    assert_eq!(
        client.provider_kind,
        credentials::CredentialProviderKind::McpOAuth
    );
    assert_eq!(client.remote_client_id, "client-1");
    assert_eq!(client.token_endpoint, "https://as.example.com/token");
    assert_eq!(
        client.authorization_endpoint,
        "https://as.example.com/authorize"
    );
    assert_eq!(
        client.client_secret.as_ref(),
        Some(&client_secret.secret_id)
    );
    // A client secret without a named method is sent with basic auth.
    assert_eq!(
        client.token_endpoint_auth_method,
        credentials::TokenEndpointAuthMethod::ClientSecretBasic
    );
    assert_eq!(client.audience, credential.audience);
    assert_eq!(client.display_name.as_deref(), Some("CRM"));
    assert_eq!(
        client.authorization_server_issuer.as_deref(),
        Some("https://as.example.com")
    );
    assert!(!client.authorization_response_iss_parameter_supported);
    assert_eq!(
        client.authorization_server_scopes_supported,
        ["tools.read", "offline_access"]
    );
    assert!(client.scopes_default.is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn a_token_set_without_a_client_secret_or_refresh_token_is_a_public_client() {
    let mut params = token_set_params();
    params.provider_id = None;
    let oauth = params.oauth.as_mut().expect("token set");
    oauth.client_secret = None;
    oauth.refresh_token = None;

    let draft = create_draft(params).await.expect("valid token set");

    let oauth = draft.oauth.as_ref().expect("renewal settings");
    assert!(oauth.client_secret.is_none());
    assert!(oauth.refresh_secret.is_none());
    assert!(draft.credential.refresh_token_secret.is_none());
    assert_eq!(
        oauth.client.token_endpoint_auth_method,
        credentials::TokenEndpointAuthMethod::None
    );
    assert_eq!(draft.credential.provider_id, "mcp");
}

#[tokio::test(flavor = "current_thread")]
async fn a_custom_token_set_needs_no_audience() {
    let mut params = token_set_params();
    params.provider_id = None;
    params.audience = None;
    params.oauth.as_mut().expect("token set").kind = api::CredentialOAuthKind::Custom;

    let draft = create_draft(params).await.expect("valid token set");

    assert_eq!(
        draft.credential.provider_kind,
        credentials::CredentialProviderKind::CustomOAuth
    );
    assert_eq!(draft.credential.provider_id, "oauth");
    assert!(
        draft
            .oauth
            .expect("renewal settings")
            .client
            .audience
            .is_none()
    );
}

#[tokio::test(flavor = "current_thread")]
async fn a_token_set_with_unusable_renewal_settings_is_refused() {
    let refuse = |change: fn(&mut api::CredentialCreateParams)| async move {
        let mut params = token_set_params();
        change(&mut params);
        create_draft(params).await.err().map(|error| error.kind)
    };
    let invalid = Some(AgentApiErrorKind::InvalidRequest);

    // An MCP refresh is bound to the server's resource.
    assert_eq!(refuse(|params| params.audience = None).await, invalid);
    // Endpoints are https, or http on a loopback host.
    assert_eq!(
        refuse(|params| {
            params.oauth.as_mut().unwrap().token_endpoint =
                "http://as.example.com/token".to_owned();
        })
        .await,
        invalid
    );
    assert_eq!(
        refuse(|params| {
            params.oauth.as_mut().unwrap().authorization_endpoint = "not a url".to_owned();
        })
        .await,
        invalid
    );
    // The client id is a token component of at most 128 bytes.
    assert_eq!(
        refuse(|params| params.oauth.as_mut().unwrap().client_id = "c".repeat(129)).await,
        invalid
    );
    // The auth method must match whether there is a client secret.
    assert_eq!(
        refuse(|params| {
            params.oauth.as_mut().unwrap().token_endpoint_auth_method =
                Some(api::TokenEndpointAuthMethod::None);
        })
        .await,
        invalid
    );
    assert_eq!(
        refuse(|params| {
            let oauth = params.oauth.as_mut().unwrap();
            oauth.client_secret = None;
            oauth.token_endpoint_auth_method = Some(api::TokenEndpointAuthMethod::ClientSecretPost);
        })
        .await,
        invalid
    );
}

/// A token endpoint that answers every refresh with a rotated token set.
struct RotatingTokenClient {
    requests: std::sync::Mutex<Vec<credentials::OAuthTokenRequest>>,
}

#[async_trait]
impl credentials::OAuthTokenClient for RotatingTokenClient {
    async fn request_token(
        &self,
        request: &credentials::OAuthTokenRequest,
    ) -> Result<credentials::OAuthTokenResponse, credentials::OAuthTokenError> {
        self.requests.lock().unwrap().push(request.clone());
        Ok(credentials::OAuthTokenResponse {
            access_token: credentials::SecretValue::new("access-2"),
            token_type: "bearer".to_owned(),
            expires_in_secs: Some(3_600),
            refresh_token: Some(credentials::SecretValue::new("refresh-2")),
            scope: None,
        })
    }
}

#[tokio::test(flavor = "current_thread")]
async fn a_created_token_set_refreshes_through_its_own_renewal_settings() {
    let credential_store = Arc::new(credentials::InMemoryCredentialStore::new());
    let secrets = Arc::new(credentials::InMemorySecretStore::new());
    let clients = Arc::new(credentials::InMemoryOAuthClientStore::new());
    let draft = create_draft(token_set_params())
        .await
        .expect("valid token set");
    credentials_api::create_token_credential(
        credential_store.as_ref(),
        secrets.as_ref(),
        Some(clients.as_ref()),
        draft,
    )
    .await
    .expect("create the token set");

    let token_client = Arc::new(RotatingTokenClient {
        requests: Default::default(),
    });
    let broker = credentials::RegistryTokenBroker::new(
        credential_store.clone(),
        secrets.clone(),
        Arc::new(credentials::InMemoryCredentialLocks::new()),
    )
    .with_oauth_refresh(credentials::OAuthRefreshRuntime::new(
        clients.clone(),
        token_client.clone(),
    ))
    // Inside the refresh margin of the stored access token.
    .with_now_fn(Arc::new(|| 59_500));
    let token = broker
        .bearer_token(
            &credentials::CredentialId::new("cred_crm"),
            &credentials::TokenAudience::McpResource("https://crm.example.com/mcp".to_owned()),
        )
        .await
        .expect("a refreshed token");
    assert_eq!(token.expose(), "access-2");

    let requests = token_client.requests.lock().unwrap().clone();
    let [request] = requests.as_slice() else {
        panic!("one refresh: {requests:?}");
    };
    assert_eq!(request.token_endpoint, "https://as.example.com/token");
    assert_eq!(request.remote_client_id, "client-1");
    assert_eq!(
        request
            .client_secret
            .as_ref()
            .map(credentials::SecretValue::expose),
        Some("client-secret-1")
    );
    assert_eq!(
        request.resource.as_deref(),
        Some("https://crm.example.com/mcp")
    );
    let credentials::OAuthTokenGrant::RefreshToken { refresh_token } = &request.grant;
    assert_eq!(refresh_token.expose(), "refresh-1");
    let context = request.mcp.as_ref().expect("an MCP refresh");
    assert_eq!(
        context.authorization_endpoint,
        "https://as.example.com/authorize"
    );
    assert_eq!(context.requested_scopes, ["tools.read"]);

    let stored = credential_store
        .read_credential(&credentials::CredentialId::new("cred_crm"))
        .await
        .expect("credential");
    let refresh_secret = stored.refresh_token_secret.expect("rotated refresh token");
    let (_, rotated) = secrets
        .read_secret(&refresh_secret)
        .await
        .expect("rotation persisted");
    assert_eq!(rotated.expose(), "refresh-2");
}

#[tokio::test(flavor = "current_thread")]
async fn a_refused_token_set_leaves_nothing_behind() {
    let credential_store = credentials::InMemoryCredentialStore::new();
    let secrets = credentials::InMemorySecretStore::new();
    let clients = credentials::InMemoryOAuthClientStore::new();
    let first = create_draft(token_set_params())
        .await
        .expect("valid token set");
    credentials_api::create_token_credential(&credential_store, &secrets, Some(&clients), first)
        .await
        .expect("create the token set");

    // The same credential id again: the renewal settings are refused, and
    // the values written before them are removed.
    let second = create_draft(token_set_params())
        .await
        .expect("valid token set");
    let written: Vec<credentials::SecretId> = second
        .secret
        .iter()
        .chain(second.oauth.iter().flat_map(|oauth| {
            oauth
                .refresh_secret
                .iter()
                .chain(oauth.client_secret.iter())
        }))
        .map(|secret| secret.secret_id.clone())
        .collect();
    assert_eq!(written.len(), 3);
    let error = credentials_api::create_token_credential(
        &credential_store,
        &secrets,
        Some(&clients),
        second,
    )
    .await
    .expect_err("the id is in use");
    assert_eq!(error.kind, AgentApiErrorKind::Conflict);
    // The conflict names the credential id the caller chose, not the
    // internal renewal-settings row.
    assert_eq!(error.message, "credential id cred_crm is in use");
    for secret_id in &written {
        assert!(matches!(
            secrets.read_secret(secret_id).await,
            Err(credentials::CredentialRegistryError::SecretNotFound { .. })
        ));
    }

    // A credential refused after its renewal settings were written takes
    // them with it.
    let mut third = token_set_params();
    third.credential_id = Some("cred_other".to_owned());
    let third = create_draft(third).await.expect("valid token set");
    credential_store
        .create_credential(credentials::CreateCredentialRecord {
            credential_id: credentials::CredentialId::new("cred_other"),
            ..third.credential.clone()
        })
        .await
        .expect("take the id first");
    credentials_api::create_token_credential(&credential_store, &secrets, Some(&clients), third)
        .await
        .expect_err("the credential id is in use");
    assert!(matches!(
        clients
            .read_oauth_client(&credentials::OAuthClientId::new("cred_other"))
            .await,
        Err(credentials::CredentialRegistryError::ClientNotFound { .. })
    ));
}

#[tokio::test(flavor = "current_thread")]
async fn input_origin_survives_admission_and_projection_without_changing_model_content() {
    let store = harness::storage::InMemoryBlobStore::new();
    let body = store.put_bytes(b"event body".to_vec()).await.unwrap();
    let items = vec![
        InputItem::Text {
            provenance_ref: None,
            text: "human body".into(),
            origin: Some("user:operator".into()),
        },
        InputItem::TextRef {
            provenance_ref: None,
            blob_ref: body.as_str().into(),
            origin: Some("event".into()),
        },
        InputItem::Text {
            provenance_ref: None,
            text: "custom body".into(),
            origin: Some("integration:example".into()),
        },
        InputItem::Text {
            provenance_ref: None,
            text: "unknown body".into(),
            origin: None,
        },
    ];
    let entries = run_input_from_api(&store, &items).await.unwrap();
    let projector = api_projection::CoreAgentProjector::new(&store);
    let inputs = projector.project_input_entries(&entries).await.unwrap();
    let accepted = api_projection::project_context_entry_inputs(&entries);
    for (i, expected) in [
        Some("user:operator"),
        Some("event"),
        Some("integration:example"),
        None,
    ]
    .into_iter()
    .enumerate()
    {
        assert_eq!(entries[i].origin.as_deref(), expected);
        assert_eq!(accepted[i].origin.as_deref(), expected);
        let InputItem::Text { origin, text, .. } = &inputs[i] else {
            panic!("expected text input");
        };
        assert_eq!(origin.as_deref(), expected);
        assert_eq!(
            text,
            &store
                .read_text(&entries[i].content.content_ref)
                .await
                .unwrap()
        );
        let appended = context_entry_input_from_api(&store, &items[i])
            .await
            .unwrap();
        assert_eq!(appended, entries[i]);
        let entry = harness::ContextEntry {
            entry_id: harness::ContextEntryId::new(i as u64 + 1),
            key: None,
            kind: entries[i].kind.clone(),
            content: entries[i].content.clone(),
            source: harness::ContextEntrySource::Steering {
                run_id: harness::RunId::new(1),
                steering_id: harness::SteeringId::new(1),
                input_index: i as u32,
            },
            origin: entries[i].origin.clone(),
            preview: None,
            provenance_ref: None,
            token_estimate: None,
            supersedes: None,
        };
        let view = projector.project_context_entry(&entry, None).await.unwrap();
        assert_eq!(view.origin.as_deref(), expected);
        assert!(matches!(
            view.kind,
            api::ContextEntryKindView::Message {
                role: api::ContextMessageRoleView::User
            }
        ));
        assert!(matches!(
            view.source,
            Some(api::ContextEntrySourceView::Steering { .. })
        ));
    }
}

#[tokio::test(flavor = "current_thread")]
async fn input_origin_rejects_blank_and_oversized_values() {
    let store = harness::storage::InMemoryBlobStore::new();
    for origin in ["".to_owned(), "   ".to_owned(), "x".repeat(201)] {
        let item = InputItem::Text {
            provenance_ref: None,
            text: "hello".into(),
            origin: Some(origin),
        };
        assert_eq!(
            run_input_from_api(&store, std::slice::from_ref(&item))
                .await
                .unwrap_err()
                .kind,
            AgentApiErrorKind::InvalidRequest
        );
        assert_eq!(
            context_entry_input_from_api(&store, &item)
                .await
                .unwrap_err()
                .kind,
            AgentApiErrorKind::InvalidRequest
        );
    }
}

/// Every field below reaches a jsonb column, and a display name reaches a text column,
/// and neither can hold U+0000. The caller is told here rather than having the log
/// quietly change what it sent.
#[tokio::test(flavor = "current_thread")]
async fn a_nul_in_a_callers_own_field_is_an_invalid_request() {
    let store = harness::storage::InMemoryBlobStore::new();
    let image = store.put_bytes(b"png".to_vec()).await.unwrap();
    let text_with_origin = InputItem::Text {
        provenance_ref: None,
        text: "hello".into(),
        origin: Some("a\0".to_owned()),
    };
    let media_with_name = InputItem::Media {
        origin: None,
        blob_ref: image.as_str().to_owned(),
        mime: "image/png".to_owned(),
        kind: api::MediaKind::Image,
        name: Some("a\0.png".to_owned()),
    };
    for item in [&text_with_origin, &media_with_name] {
        let error = run_input_from_api(&store, std::slice::from_ref(item))
            .await
            .unwrap_err();
        assert_eq!(error.kind, AgentApiErrorKind::InvalidRequest, "{error:?}");
        assert!(error.message.contains("NUL"), "{error:?}");
    }
    let catalog = InputItem::Catalog {
        title: "cat\0alog".to_owned(),
        text: "body".to_owned(),
    };
    for item in [&text_with_origin, &media_with_name, &catalog] {
        let error = context_entry_input_from_api(&store, item)
            .await
            .unwrap_err();
        assert_eq!(error.kind, AgentApiErrorKind::InvalidRequest, "{error:?}");
        assert!(error.message.contains("NUL"), "{error:?}");
    }
    assert_eq!(
        input::reject_nul("displayName", "bad\0name")
            .unwrap_err()
            .kind,
        AgentApiErrorKind::InvalidRequest
    );
    input::reject_nul("displayName", "fine \u{FFFD} name").expect("only NUL is refused");
}

#[tokio::test(flavor = "current_thread")]
async fn skill_list_reads_latest_structured_provenance() {
    let blobs = harness::storage::InMemoryBlobStore::new();
    let mut state = harness::CoreAgentState::new();
    assert!(
        super::skills::skill_list_from_context(&blobs, &state)
            .await
            .unwrap()
            .catalogs
            .is_empty()
    );
    for (id, name) in [(1, "old"), (2, "current")] {
        let catalog = SkillCatalogSnapshot::new(
            vec![test_skill_metadata("skill:review", name, true)],
            Vec::new(),
        );
        let source_ref = blobs
            .put_bytes(serde_json::to_vec(&catalog).unwrap())
            .await
            .unwrap();
        let input = tools::skills::skill_catalog_context_input(&blobs, &catalog, source_ref)
            .await
            .unwrap();
        state.context.entries.push(ContextEntry {
            entry_id: harness::ContextEntryId::new(id),
            key: Some(ContextEntryKey::new(SKILL_CATALOG_CONTEXT_KEY)),
            kind: input.kind,
            source: harness::ContextEntrySource::ContextEdit,
            content: input.content,
            preview: input.preview,
            origin: input.origin,
            provenance_ref: input.provenance_ref,
            token_estimate: input.token_estimate,
            supersedes: (id == 2).then(|| harness::ContextEntryId::new(1)),
        });
    }
    assert!(
        super::skills::skill_list_from_context(&blobs, &state)
            .await
            .unwrap()
            .catalogs
            .is_empty()
    );
    let mut config =
        harness_session_config_from_api(api::SessionConfig::default(), openai_model()).unwrap();
    config.features.vfs = Some(harness::VfsFeature {
        skills: Some(harness::VfsSkillsConfig::default()),
        ..Default::default()
    });
    state.lifecycle.config = Some(config);
    let response = super::skills::skill_list_from_context(&blobs, &state)
        .await
        .unwrap();
    assert_eq!(response.catalogs[0].skills[0].name, "current");
    assert_eq!(
        response.catalogs[0].catalog_ref.as_deref(),
        state.context.entries[1]
            .provenance_ref
            .as_ref()
            .map(BlobRef::as_str)
    );
    use tools::skills::environment::{
        ENVIRONMENT_SKILL_CATALOG_CONTEXT_KEY, EnvironmentSkill, EnvironmentSkillAvailability,
        EnvironmentSkillCatalog,
    };
    let vfs = response.catalogs[0].clone();
    let mut environment = EnvironmentSkillCatalog::unavailable("machine");
    environment.availability = EnvironmentSkillAvailability::Stale;
    environment.warnings = vec!["scan incomplete".into()];
    environment.skills.push(EnvironmentSkill {
        root: "/skills/system".into(),
        skill_id: tools::skills::SkillId::new("environment:review"),
        name: "current".into(),
        description: "same named skill".into(),
        short_description: None,
        skill_dir_path: "/skills/system/current".into(),
        skill_doc_path: "/skills/system/current/SKILL.md".into(),
    });
    let reference = blobs
        .put_bytes(serde_json::to_vec(&environment).unwrap())
        .await
        .unwrap();
    let mut entry = state.context.entries[1].clone();
    entry.entry_id = harness::ContextEntryId::new(3);
    entry.key = Some(ContextEntryKey::new(ENVIRONMENT_SKILL_CATALOG_CONTEXT_KEY));
    entry.supersedes = None;
    entry.provenance_ref = Some(reference.clone());
    state.context.entries.push(entry);
    state.environment.active_environment_id = Some(harness::EnvironmentId::new("machine"));
    let response = super::skills::skill_list_from_context(&blobs, &state)
        .await
        .unwrap();
    assert_eq!(response.catalogs.len(), 2);
    assert_eq!(response.catalogs[0], vfs);
    let projected = &response.catalogs[1];
    assert_eq!(
        projected.source,
        api::SkillCatalogSource::Environment {
            environment_id: "machine".into()
        }
    );
    assert_eq!(projected.catalog_ref.as_deref(), Some(reference.as_str()));
    assert_eq!(projected.availability, api::SkillCatalogAvailability::Stale);
    assert_eq!(projected.warnings, environment.warnings);
    assert_eq!(projected.skills[0].name, vfs.skills[0].name);
    assert_eq!(projected.skills[0].location, vfs.skills[0].location);
    let json = serde_json::to_value(&response).unwrap();
    assert!(json["catalogs"][1].get("contextKey").is_none());
    assert!(
        json["catalogs"][1]["skills"][0]["location"]
            .get("environmentId")
            .is_none()
    );
    for selection in [Some(harness::EnvironmentId::new("other")), None] {
        state.environment.active_environment_id = selection;
        assert_eq!(
            super::skills::skill_list_from_context(&blobs, &state)
                .await
                .unwrap()
                .catalogs,
            vec![vfs.clone()]
        );
    }
    state.environment.active_environment_id = Some(harness::EnvironmentId::new("machine"));
    state
        .lifecycle
        .config
        .as_mut()
        .unwrap()
        .features
        .vfs
        .as_mut()
        .unwrap()
        .skills = None;
    let disabled = super::skills::skill_list_from_context(&blobs, &state)
        .await
        .unwrap();
    assert_eq!(disabled.catalogs.len(), 1);
    assert_eq!(
        disabled.catalogs[0].source,
        api::SkillCatalogSource::Environment {
            environment_id: "machine".into()
        }
    );
    state.context.entries.retain(|entry| {
        entry.key.as_ref().unwrap().as_str() == ENVIRONMENT_SKILL_CATALOG_CONTEXT_KEY
    });
    environment.skills.clear();
    environment.availability = EnvironmentSkillAvailability::Unavailable;
    state.context.entries[0].provenance_ref = Some(
        blobs
            .put_bytes(serde_json::to_vec(&environment).unwrap())
            .await
            .unwrap(),
    );
    let response = super::skills::skill_list_from_context(&blobs, &state)
        .await
        .unwrap();
    assert_eq!(response.catalogs.len(), 1);
    assert!(response.catalogs[0].skills.is_empty());
    assert_eq!(
        response.catalogs[0].availability,
        api::SkillCatalogAvailability::Unavailable
    );
}

#[test]
fn environment_access_ladder_derives_the_union_tool_surface() {
    fn config_for(attachments: serde_json::Value) -> harness::SessionConfig {
        let features = serde_json::json!({
            "vfs":{"workspaces":[{"path":"/workspace","workspaceId":"ws_1","access":"edit"}]},
            "environments":{"skills":{},"prompts":{},"environments":attachments}
        });
        harness_session_config_from_api(
            serde_json::from_value(serde_json::json!({"features":features})).unwrap(),
            openai_model(),
        )
        .unwrap()
    }
    fn assert_surface(config: &harness::SessionConfig, access: Option<harness::EnvironmentAccess>) {
        let registered = tools::toolset::register_toolset(
            &GatewayAgentApi::session_toolset_config(config, true, false),
        )
        .unwrap();
        let edit = access.is_some_and(|access| access.allows_edit());
        let exec = access.is_some_and(|access| access.allows_exec());
        for (id, granted) in [
            ("env.read_file", access.is_some()),
            ("env.grep", access.is_some()),
            ("env.glob", access.is_some()),
            ("env.list_dir", access.is_some()),
            ("env.write_file", edit),
            ("env.edit_file", edit),
            ("env.apply_patch", edit),
            ("env.run_process", exec),
            ("env.continue_process", exec),
            ("vfs.materialize", edit),
            ("vfs.capture", access.is_some()),
        ] {
            assert_eq!(
                registered.tools.contains_key(&ToolId::new(id)),
                granted,
                "{id} under {access:?}"
            );
        }
        let absent = tools::toolset::register_toolset(&GatewayAgentApi::session_toolset_config(
            config, false, false,
        ))
        .unwrap();
        assert!(!absent.tools.contains_key(&ToolId::new("env.read_file")));
        assert!(!absent.tools.contains_key(&ToolId::new("env.run_process")));
    }

    // No attachment: the feature is granted but installs no machine tools.
    assert_surface(&config_for(serde_json::json!([])), None);
    for (access, level) in [
        ("read", harness::EnvironmentAccess::Read),
        ("edit", harness::EnvironmentAccess::Edit),
        ("exec", harness::EnvironmentAccess::Exec),
        ("jobs", harness::EnvironmentAccess::Jobs),
    ] {
        assert_surface(
            &config_for(serde_json::json!([{"environmentId":"env_a","access":access}])),
            Some(level),
        );
    }
    // Two attachments install the union; the narrower one is enforced at
    // execution, not by hiding tools.
    assert_surface(
        &config_for(serde_json::json!([
            {"environmentId":"env_a","access":"read"},
            {"environmentId":"env_b","access":"exec"}
        ])),
        Some(harness::EnvironmentAccess::Exec),
    );
}

#[test]
fn a_missing_resource_names_only_its_kind_and_id() {
    assert_eq!(
        super::authorization::not_found(&ResourceRef::McpServer("crm".into())).message,
        "MCP server not found: crm"
    );
    assert_eq!(
        super::authorization::not_found(&ResourceRef::Environment("prod-1".into())).message,
        "environment not found: prod-1"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn text_inputs_preserve_generic_provenance_at_all_input_boundaries() {
    let store = harness::storage::InMemoryBlobStore::new();
    let source = store
        .put_bytes(b"source document or recording".to_vec())
        .await
        .unwrap();
    let text = "[audio transcript: quoted]\nReviewed text";
    let reference = store.put_bytes(text.as_bytes().to_vec()).await.unwrap();
    for item in [
        InputItem::Text {
            origin: Some("user:test".into()),
            text: text.into(),
            provenance_ref: Some(source.to_string()),
        },
        InputItem::TextRef {
            origin: Some("user:test".into()),
            blob_ref: reference.to_string(),
            provenance_ref: Some(source.to_string()),
        },
    ] {
        let run = run_input_from_api(&store, std::slice::from_ref(&item))
            .await
            .unwrap();
        let append = context_entry_input_from_api(&store, &item).await.unwrap();
        assert_eq!(run, vec![append.clone()]);
        assert_eq!(append.content, harness::ContentRef::text(reference.clone()));
        assert_eq!(append.provenance_ref.as_ref(), Some(&source));
        assert_eq!(append.origin.as_deref(), Some("user:test"));
        let projected = api_projection::CoreAgentProjector::new(&store)
            .project_input_entries(&run)
            .await
            .unwrap();
        assert_eq!(
            projected,
            vec![InputItem::Text {
                origin: Some("user:test".into()),
                text: text.into(),
                provenance_ref: Some(source.to_string())
            }]
        );
        let result = context_append_result("note".into(), ContextAppendStatus::Applied, &append);
        assert_eq!(
            result.entry.unwrap().provenance_ref,
            Some(source.to_string())
        );
    }
    let plain = context_entry_input_from_api(
        &store,
        &InputItem::Text {
            origin: None,
            text: "edited dictation".into(),
            provenance_ref: None,
        },
    )
    .await
    .unwrap();
    assert!(plain.provenance_ref.is_none());
}

#[tokio::test(flavor = "current_thread")]
async fn text_input_provenance_requires_an_existing_source_blob() {
    let store = harness::storage::InMemoryBlobStore::new();
    let text_ref = store.put_bytes(b"text".to_vec()).await.unwrap();
    for reference in [
        "not-a-blob".into(),
        BlobRef::from_bytes(b"missing source").to_string(),
    ] {
        for item in [
            InputItem::Text {
                origin: None,
                text: "text".into(),
                provenance_ref: Some(reference.clone()),
            },
            InputItem::TextRef {
                origin: None,
                blob_ref: text_ref.to_string(),
                provenance_ref: Some(reference.clone()),
            },
        ] {
            let run_error = run_input_from_api(&store, std::slice::from_ref(&item))
                .await
                .unwrap_err();
            let append_error = context_entry_input_from_api(&store, &item)
                .await
                .unwrap_err();
            assert_eq!(run_error.kind, AgentApiErrorKind::InvalidRequest);
            assert_eq!(append_error.kind, run_error.kind);
        }
    }
}

#[test]
fn code_mode_api_grant_round_trips_and_keeps_binding_deadline_immutable() {
    let config = harness_session_config_from_api(
        api::SessionConfig {
            features: Some(api::FeaturesConfig {
                code_mode: Some(api::CodeModeFeature {
                    timeout_ms: 45,
                    allowed_tools: Some(vec![]),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        },
        openai_model(),
    )
    .unwrap();
    config.validate().unwrap();
    let feature = config.features.code_mode.as_ref().unwrap();
    assert_eq!(feature.allowed_tools, Some(vec![]));
    assert_eq!(feature.limits.timeout_ms, 45);
    assert_eq!(feature.limits.max_tool_calls, 128);
    let projected = api_projection::session_config_to_api(&config).unwrap();
    assert_eq!(
        projected.features.unwrap().code_mode.unwrap().timeout_ms,
        45
    );

    let mut state = harness::CoreAgentState::new();
    let tool_id = WorkflowToolId::new(tools::code::CODE_EXECUTE_WORKFLOW_TOOL_ID);
    let binding = harness::WorkflowToolBinding::admit(
        uuid::Uuid::from_u128(1),
        harness::WorkflowToolDefinition {
            workflow_tool_id: tool_id.clone(),
            schema_revision: 1,
            semantic_type: tools::code::CODE_EXECUTE_WORKFLOW_SEMANTIC_TYPE.into(),
            tool: tools::definitions::register(
                "code.execute",
                Default::default(),
                harness::ToolParallelism::ParallelSafe,
                Default::default(),
            ),
        },
        harness::WorkflowToolTarget::Bound {
            receiver: harness::WorkflowEndpointRef {
                workflow_id: "receiver".into(),
                workflow_kind: "code.execution".into(),
            },
            dispatch: harness::BoundWorkflowToolDispatch::Push,
        },
        harness::WorkflowToolCompletion::Joined {
            reply_schema_ref: None,
            deadline_after_ms: Some(tools::code::CODE_EXECUTION_OVERHEAD_MS + 44),
        },
    )
    .unwrap();
    state.workflow_tools.bindings.insert(tool_id, binding);
    assert!(validate_code_deadline_for_existing_bindings(&state, &config.features).is_err());
    let mut features = config.features;
    features.code_mode.as_mut().unwrap().limits.timeout_ms = 44;
    validate_code_deadline_for_existing_bindings(&state, &features).unwrap();
}

#[test]
fn prepared_toolsets_refuse_what_every_turn_would_refuse() {
    let config = |api_kind, tool_choice| harness::SessionConfig {
        model: harness::ModelSelection {
            api_kind,
            provider_id: "provider".to_owned(),
            model: "model".to_owned(),
        },
        generation: harness::GenerationConfig {
            tool_choice,
            ..Default::default()
        },
        limits: Default::default(),
        context: Default::default(),
        features: Default::default(),
    };
    let record = test_mcp_server_record("crm", mcp::McpServerStatus::Active);
    let tool = mcp_api::mcp_tool_from_config_attachment(&mcp_config_attachment(), &record, None)
        .expect("provider-executed tool");
    let tools = BTreeMap::from([(tool.id.clone(), tool.clone())]);

    let refused = session_preparation::validate_prepared_toolset(
        &config(harness::ProviderApiKind::OpenAiCompletions, None),
        &tools,
        false,
    )
    .expect_err("completions cannot run a provider-executed MCP tool");
    assert_eq!(refused.kind, AgentApiErrorKind::InvalidRequest);
    assert!(refused.message.contains("provider-executed MCP tool"));

    let dangling = Some(harness::ToolChoice::Specific {
        tool_id: harness::ToolId::new("typo"),
    });
    let refused = session_preparation::validate_prepared_toolset(
        &config(harness::ProviderApiKind::OpenAiResponses, dangling.clone()),
        &tools,
        false,
    )
    .expect_err("the choice names no tool");
    assert_eq!(refused.kind, AgentApiErrorKind::InvalidRequest);
    assert_eq!(
        refused.message,
        "tool_choice references missing active tool typo"
    );

    // With a server left out the choice may be naming its tool. Runs fail on it,
    // which is the funnel that reports it, rather than preparation refusing them.
    session_preparation::validate_prepared_toolset(
        &config(harness::ProviderApiKind::OpenAiResponses, dangling),
        &tools,
        true,
    )
    .expect("a left-out server does not refuse preparation");

    let chosen = Some(harness::ToolChoice::Specific {
        tool_id: tool.id.clone(),
    });
    session_preparation::validate_prepared_toolset(
        &config(harness::ProviderApiKind::OpenAiResponses, chosen),
        &tools,
        false,
    )
    .expect("a real choice on an API kind that can run the tool");
}

#[test]
fn only_the_timers_grant_installs_sleep() {
    let surface = |features: harness::FeaturesConfig| {
        let mut config = session_config_for_toolset();
        config.features = features;
        tools::toolset::register_toolset(&GatewayAgentApi::session_toolset_config(
            &config, false, false,
        ))
        .unwrap()
        .tools
    };
    let timers = || Some(harness::TimersFeature::default());
    let subagents = || Some(harness::SubagentsFeature::default());

    let spawn_only = surface(harness::FeaturesConfig {
        subagents: subagents(),
        ..Default::default()
    });
    for tool in [
        harness::AWAIT_TOOL_ID,
        harness::CANCEL_TOOL_ID,
        harness::DETACH_TOOL_ID,
    ] {
        assert!(spawn_only.contains_key(&ToolId::new(tool)), "{tool}");
    }
    assert!(!spawn_only.contains_key(&ToolId::new(harness::SLEEP_TOOL_ID)));

    for features in [
        harness::FeaturesConfig {
            timers: timers(),
            ..Default::default()
        },
        harness::FeaturesConfig {
            timers: timers(),
            subagents: subagents(),
            ..Default::default()
        },
    ] {
        assert!(surface(features).contains_key(&ToolId::new(harness::SLEEP_TOOL_ID)));
    }
}

#[test]
fn a_root_can_list_and_message_native_or_external_delegates() {
    let mut config = session_config_for_toolset();
    let visible = |config: &harness::SessionConfig| {
        GatewayAgentApi::session_toolset_config(config, false, false).agent_message
    };
    assert!(!visible(&config));
    config.features.subagents = Some(harness::SubagentsFeature::default());
    assert!(!visible(&config));
    config
        .features
        .subagents
        .as_mut()
        .unwrap()
        .allow_environment_agents = true;
    assert!(visible(&config));
    config
        .features
        .subagents
        .as_mut()
        .unwrap()
        .allow_environment_agents = false;
    config
        .features
        .subagents
        .as_mut()
        .unwrap()
        .agents
        .push(harness::SubagentAgentConfig {
            profile_id: "writer".into(),
        });
    assert!(visible(&config));
}

fn session_config_for_toolset() -> harness::SessionConfig {
    harness_session_config_from_api(api::SessionConfig::default(), openai_model()).unwrap()
}

fn attachment_to(server_id: &str, tools: Option<&[&str]>) -> harness::McpServerAttachment {
    harness::McpServerAttachment {
        server_id: server_id.to_owned(),
        tools: tools.map(|tools| tools.iter().map(|tool| (*tool).to_owned()).collect()),
    }
}

fn features_attaching(servers: Vec<harness::McpServerAttachment>) -> harness::FeaturesConfig {
    harness::FeaturesConfig {
        mcp: Some(harness::McpFeature {
            servers,
            ..Default::default()
        }),
        ..Default::default()
    }
}

#[test]
fn a_request_only_answers_for_the_attachments_it_adds() {
    let crm = attachment_to("crm", None);
    let held = features_attaching(vec![crm.clone()]);
    let docs = attachment_to("docs", None);
    let document = features_attaching(vec![crm.clone(), docs.clone()]);

    // Creation names everything, a put only what the session does not hold.
    assert_eq!(
        api_config::NewlyNamed::in_document(&document, None).mcp(),
        [crm.clone(), docs.clone()]
    );
    assert_eq!(
        api_config::NewlyNamed::in_document(&document, Some(&held)).mcp(),
        [docs]
    );
    assert!(
        api_config::NewlyNamed::in_document(&held, Some(&held))
            .mcp()
            .is_empty()
    );

    // Narrowing a held server's tools is a new request of that server.
    let narrowed = attachment_to("crm", Some(&["search"]));
    assert_eq!(
        api_config::NewlyNamed::in_document(
            &features_attaching(vec![narrowed.clone()]),
            Some(&held)
        )
        .mcp(),
        [narrowed]
    );
}

#[test]
fn a_catalog_action_makes_an_attachment_unavailable_and_an_outage_does_not() {
    for error in [
        mcp_api::mcp_tool_from_config_attachment(
            &mcp_config_attachment(),
            &test_mcp_server_record("crm", mcp::McpServerStatus::Disabled),
            None,
        )
        .unwrap_err(),
        mcp_api::mcp_tool_from_config_attachment(
            &mcp_config_attachment(),
            &test_mcp_server_record("crm", mcp::McpServerStatus::NeedsAuthConfig),
            None,
        )
        .unwrap_err(),
        mcp_api::map_mcp_error(mcp::McpRegistryError::NotFound {
            server_id: mcp::McpServerId::new("crm"),
        }),
        map_credential_error(credentials::CredentialRegistryError::CredentialNotFound {
            credential_id: credentials::CredentialId::new("credential"),
        }),
    ] {
        assert!(mcp_api::mcp_attachment_is_unavailable(&error), "{error:?}");
    }
    let outage = mcp_api::map_mcp_error(mcp::McpRegistryError::Store {
        message: "connection refused".to_owned(),
    });
    assert!(!mcp_api::mcp_attachment_is_unavailable(&outage));
}

#[tokio::test(flavor = "current_thread")]
async fn the_model_is_told_which_servers_it_cannot_use_and_why() {
    let blobs = harness::storage::InMemoryBlobStore::new();
    assert_eq!(mcp_api::mcp_catalog_entry(&blobs, &[]).await.unwrap(), None);

    let unavailable = |server: &str, error: AgentApiError| mcp_api::UnavailableMcpServer {
        attachment: attachment_to(server, None),
        error,
    };
    let entry = mcp_api::mcp_catalog_entry(
        &blobs,
        &[
            unavailable(
                "crm",
                AgentApiError::rejected("MCP server is disabled: crm"),
            ),
            unavailable(
                "docs",
                AgentApiError::not_found("MCP server not found: docs"),
            ),
        ],
    )
    .await
    .unwrap()
    .expect("a notice");
    assert!(matches!(
        entry.kind,
        harness::ContextEntryKind::Catalog { .. }
    ));
    let text =
        String::from_utf8(blobs.read_bytes(&entry.content.content_ref).await.unwrap()).unwrap();
    assert!(
        text.contains("- crm: MCP server is disabled: crm\n"),
        "{text}"
    );
    assert!(
        text.contains("- docs: MCP server not found: docs\n"),
        "{text}"
    );
}

#[test]
fn a_request_only_answers_for_a_default_it_changes() {
    fn attached(id: &str, default: bool) -> harness::EnvironmentAttachment {
        harness::EnvironmentAttachment {
            environment_id: id.to_owned(),
            default,
            access: harness::EnvironmentAccess::Read,
            working_directory: None,
        }
    }
    let features = |attachments: Vec<harness::EnvironmentAttachment>| harness::FeaturesConfig {
        environments: Some(harness::EnvironmentsFeature {
            environments: attachments,
            ..Default::default()
        }),
        ..Default::default()
    };
    let on_a = features(vec![attached("a", true), attached("b", false)]);
    let named = |document: &harness::FeaturesConfig, current| {
        api_config::NewlyNamed::in_document(document, current)
            .default_environment()
            .map(str::to_owned)
    };

    assert_eq!(named(&on_a, None).as_deref(), Some("a"));
    // Saving other settings beside a default that has since closed still works.
    assert_eq!(named(&on_a, Some(&on_a)), None);
    let on_b = features(vec![attached("a", false), attached("b", true)]);
    assert_eq!(named(&on_b, Some(&on_a)).as_deref(), Some("b"));
    let no_default = features(vec![attached("a", false)]);
    assert_eq!(named(&no_default, Some(&on_a)), None);
}

fn compose_params(target: &[u8], parts: &[&[u8]]) -> api::BlobComposeParams {
    api::BlobComposeParams {
        blob_ref: harness::BlobRef::from_bytes(target).as_str().to_owned(),
        parts: parts
            .iter()
            .map(|part| harness::BlobRef::from_bytes(part).as_str().to_owned())
            .collect(),
        size_bytes: target.len() as u64,
    }
}

#[tokio::test(flavor = "current_thread")]
async fn compose_blob_joins_parts_in_order_and_repeats_idempotently() {
    let store = harness::storage::InMemoryBlobStore::new();
    let first = vec![1u8; harness::storage::MAX_BLOB_RANGE_BYTES + 7];
    let second = b"tail".to_vec();
    store.put_bytes(first.clone()).await.unwrap();
    store.put_bytes(second.clone()).await.unwrap();
    let joined = [first.as_slice(), second.as_slice(), first.as_slice()].concat();
    let params = compose_params(&joined, &[&first, &second, &first]);

    let result = blobs::compose_blob(&store, params.clone())
        .await
        .expect("compose");
    assert_eq!(result.blob_ref, params.blob_ref);
    assert_eq!(result.bytes, joined.len() as u64);
    let stored = store
        .read_bytes(&harness::BlobRef::from_bytes(&joined))
        .await
        .unwrap();
    assert_eq!(stored, joined);

    let again = blobs::compose_blob(&store, params)
        .await
        .expect("compose again");
    assert_eq!(again.bytes, joined.len() as u64);
}

#[tokio::test(flavor = "current_thread")]
async fn compose_blob_refuses_wrong_lengths_digests_and_missing_parts() {
    let store = harness::storage::InMemoryBlobStore::new();
    store.put_bytes(b"abc".to_vec()).await.unwrap();
    store.put_bytes(b"def".to_vec()).await.unwrap();
    let kind = |result: Result<api::BlobPutResult, AgentApiError>| result.unwrap_err().kind;

    let mut wrong_size = compose_params(b"abcdef", &[b"abc", b"def"]);
    wrong_size.size_bytes = 5;
    assert_eq!(
        kind(blobs::compose_blob(&store, wrong_size).await),
        AgentApiErrorKind::InvalidRequest
    );

    let mut wrong_digest = compose_params(b"abcdef", &[b"abc", b"def"]);
    wrong_digest.blob_ref = harness::BlobRef::from_bytes(b"defabc").as_str().to_owned();
    assert_eq!(
        kind(blobs::compose_blob(&store, wrong_digest).await),
        AgentApiErrorKind::InvalidRequest
    );
    assert!(
        !store
            .has_blob(&harness::BlobRef::from_bytes(b"abcdef"))
            .await
            .unwrap()
    );

    let missing = compose_params(b"abcxyz", &[b"abc", b"xyz"]);
    assert_eq!(
        kind(blobs::compose_blob(&store, missing).await),
        AgentApiErrorKind::InvalidRequest
    );

    let mut none = compose_params(b"", &[]);
    none.parts.clear();
    assert_eq!(
        kind(blobs::compose_blob(&store, none).await),
        AgentApiErrorKind::InvalidRequest
    );
    let mut too_many = compose_params(b"abc", &[b"abc"]);
    too_many.parts = vec![too_many.parts[0].clone(); api::MAX_BLOB_COMPOSE_PARTS + 1];
    assert_eq!(
        kind(blobs::compose_blob(&store, too_many).await),
        AgentApiErrorKind::InvalidRequest
    );
}

fn router_put(
    secret: Option<&str>,
    display_name: &str,
    clear_secret: bool,
    dry_run: bool,
) -> CredentialProviderPutParams {
    CredentialProviderPutParams {
        vault: "6f9619ff-8b86-4011-b42d-00cf4fc964ff".to_owned(),
        provider_id: "model:router".to_owned(),
        display_name: Some(display_name.to_owned()),
        config: api::CredentialProviderConfigInput::ModelApiKey { endpoint: None },
        secret: secret.map(str::to_owned),
        clear_secret,
        dry_run,
        bindable: None,
    }
}

/// `providers/put` as the gateway runs it, over the given stores.
async fn declare_provider(
    providers: &dyn credentials::CredentialProviderStore,
    secrets: &dyn credentials::SecretStore,
    params: CredentialProviderPutParams,
    now_ms: i64,
) -> Result<CredentialProviderPutResponse, AgentApiError> {
    let dry_run = params.dry_run;
    let (draft, clear_secret) = github_api::credential_provider_put_draft(params, now_ms)?;
    github_api::declare_credential_provider(
        providers,
        secrets,
        draft,
        clear_secret,
        dry_run,
        credentials_api::ProviderVault {
            vault_id: uuid::Uuid::from_u128(1),
            bindable_default: credentials::OWN_VAULT_PROVIDER_BINDABLE_DEFAULT,
        },
    )
    .await
}

async fn stored_key(
    providers: &dyn credentials::CredentialProviderStore,
    secrets: &dyn credentials::SecretStore,
) -> Option<String> {
    let provider = providers
        .read_credential_provider(&credentials::CredentialProviderId::new("model:router"))
        .await
        .expect("the provider exists");
    let secret_id = provider.credential_secret?;
    let (_, value) = secrets.read_secret(&secret_id).await.expect("key");
    Some(value.expose().to_owned())
}

async fn stored_secret_id(
    providers: &dyn credentials::CredentialProviderStore,
) -> Option<credentials::SecretId> {
    providers
        .read_credential_provider(&credentials::CredentialProviderId::new("model:router"))
        .await
        .expect("the provider exists")
        .credential_secret
}

#[tokio::test(flavor = "current_thread")]
async fn a_model_provider_is_declared_without_its_key_and_keeps_one_set_later() {
    let providers = credentials::InMemoryCredentialProviderStore::new();
    let secrets = credentials::InMemorySecretStore::new();
    let declare = |params| declare_provider(&providers, &secrets, params, 4_000);

    // Missing, no key: a dry run says it would be created without one and
    // writes nothing.
    let preview = declare(router_put(None, "Router", false, true))
        .await
        .expect("dry run");
    assert!(preview.created && !preview.secret_replaced);
    assert!(!preview.provider.has_secret);
    assert!(matches!(
        providers
            .read_credential_provider(&credentials::CredentialProviderId::new("model:router"))
            .await,
        Err(credentials::CredentialRegistryError::ProviderNotFound { .. })
    ));

    // Created without its key, and active.
    let created = declare(router_put(None, "Router", false, false))
        .await
        .expect("create without a key");
    assert!(created.created && !created.secret_replaced);
    assert!(!created.provider.has_secret);
    assert_eq!(
        created.provider.status,
        api::CredentialProviderStatus::Active
    );

    // As declared: unchanged. Other settings change and it still has no key.
    let same = declare_provider(
        &providers,
        &secrets,
        CredentialProviderPutParams {
            vault: "6f9619ff-8b86-4011-b42d-00cf4fc964ff".to_owned(),
            provider_id: "router".to_owned(),
            ..router_put(None, "Router", false, false)
        },
        5_000,
    )
    .await
    .expect("declare again");
    assert!(!same.created && !same.secret_replaced);
    assert_eq!(same.provider.provider_id, "model:router");
    assert_eq!(same.provider.updated_at_ms, created.provider.updated_at_ms);
    let renamed = declare(router_put(None, "Models", false, false))
        .await
        .expect("rename without a key");
    assert!(!renamed.secret_replaced && !renamed.provider.has_secret);
    assert_eq!(renamed.provider.display_name.as_deref(), Some("Models"));

    // The first key counts as replaced; a dry run stores nothing.
    let preview = declare(router_put(Some("first-key"), "Models", false, true))
        .await
        .expect("dry run");
    assert!(!preview.created && preview.secret_replaced);
    assert!(preview.provider.has_secret);
    assert_eq!(stored_key(&providers, &secrets).await, None);
    let set = declare(router_put(Some("first-key"), "Models", false, false))
        .await
        .expect("set the first key");
    assert!(set.secret_replaced && set.provider.has_secret);
    assert_eq!(
        stored_key(&providers, &secrets).await.as_deref(),
        Some("first-key")
    );

    // The same key: unchanged.
    let same = declare_provider(
        &providers,
        &secrets,
        router_put(Some("first-key"), "Models", false, false),
        6_000,
    )
    .await
    .expect("declare again");
    assert!(!same.secret_replaced);
    assert_eq!(same.provider.updated_at_ms, set.provider.updated_at_ms);

    // Left out: unchanged with its settings as stored, and kept while other
    // settings change; a dry run says the key is not replaced.
    let same = declare(router_put(None, "Models", false, false))
        .await
        .expect("declare without the key");
    assert!(!same.secret_replaced && same.provider.has_secret);
    assert_eq!(same.provider.updated_at_ms, set.provider.updated_at_ms);
    let preview = declare(router_put(None, "Router", false, true))
        .await
        .expect("dry run");
    assert!(!preview.secret_replaced && preview.provider.has_secret);
    let renamed = declare(router_put(None, "Router", false, false))
        .await
        .expect("rename keeping the key");
    assert!(!renamed.secret_replaced && renamed.provider.has_secret);
    assert_eq!(
        stored_key(&providers, &secrets).await.as_deref(),
        Some("first-key")
    );

    // A different key replaces it, and the old one is deleted.
    let first = stored_secret_id(&providers).await.expect("first key");
    let replaced = declare(router_put(Some("second-key"), "Router", false, false))
        .await
        .expect("replace the key");
    assert!(replaced.secret_replaced);
    assert_eq!(
        stored_key(&providers, &secrets).await.as_deref(),
        Some("second-key")
    );
    assert!(secrets.read_secret(&first).await.is_err());

    // clearSecret removes it; a dry run only reports that.
    let second = stored_secret_id(&providers).await.expect("second key");
    let preview = declare(router_put(None, "Router", true, true))
        .await
        .expect("dry run");
    assert!(preview.secret_replaced && !preview.provider.has_secret);
    assert!(stored_key(&providers, &secrets).await.is_some());
    let cleared = declare(router_put(None, "Router", true, false))
        .await
        .expect("clear the key");
    assert!(cleared.secret_replaced && !cleared.provider.has_secret);
    assert_eq!(stored_key(&providers, &secrets).await, None);
    assert!(secrets.read_secret(&second).await.is_err());

    // Nothing left to clear: unchanged.
    let same = declare(router_put(None, "Router", true, false))
        .await
        .expect("clear again");
    assert!(!same.secret_replaced && !same.provider.has_secret);
}

#[tokio::test(flavor = "current_thread")]
async fn a_provider_declaration_refuses_what_cannot_hold_or_lose_a_secret() {
    let providers = credentials::InMemoryCredentialProviderStore::new();
    let secrets = credentials::InMemorySecretStore::new();
    let kind = |result: Result<CredentialProviderPutResponse, AgentApiError>| {
        result.expect_err("refused").kind
    };

    // A key and its removal at once.
    assert_eq!(
        kind(
            declare_provider(
                &providers,
                &secrets,
                router_put(Some("key"), "Router", true, false),
                1
            )
            .await
        ),
        AgentApiErrorKind::InvalidRequest
    );

    // Kinds that take no secret have none to clear.
    let endpoint = api::ModelEndpointConfig {
        base_url: "https://router.example/v1".to_owned(),
        headers: Default::default(),
        api_kinds: vec!["openai:completions".to_owned()],
    };
    for config in [
        api::CredentialProviderConfigInput::ModelEndpoint {
            endpoint: endpoint.clone(),
        },
        api::CredentialProviderConfigInput::ModelOAuth {
            credential_id: "cred_model".to_owned(),
            audience: None,
            endpoint: None,
        },
    ] {
        let params = CredentialProviderPutParams {
            vault: "6f9619ff-8b86-4011-b42d-00cf4fc964ff".to_owned(),
            config,
            ..router_put(None, "Router", true, false)
        };
        assert_eq!(
            kind(declare_provider(&providers, &secrets, params, 1).await),
            AgentApiErrorKind::InvalidRequest
        );
    }

    // A GitHub App needs its private key: it is neither created without one
    // nor cleared, and keeps it when it is left out.
    let github = |secret: Option<&str>, display_name: &str, clear_secret: bool| {
        CredentialProviderPutParams {
            vault: "6f9619ff-8b86-4011-b42d-00cf4fc964ff".to_owned(),
            provider_id: "github".to_owned(),
            display_name: Some(display_name.to_owned()),
            config: api::CredentialProviderConfigInput::GitHubApp {
                app_id: "12345".to_owned(),
                api_base_url: None,
            },
            secret: secret.map(str::to_owned),
            clear_secret,
            dry_run: false,
            bindable: None,
        }
    };
    assert_eq!(
        kind(declare_provider(&providers, &secrets, github(None, "App", false), 1).await),
        AgentApiErrorKind::InvalidRequest
    );
    let key = include_str!("../../../../credentials/testdata/github_app_test_key.pem");
    declare_provider(&providers, &secrets, github(Some(key), "App", false), 1)
        .await
        .expect("create with its key");
    let renamed = declare_provider(&providers, &secrets, github(None, "Renamed", false), 2)
        .await
        .expect("rename keeping the key");
    assert!(!renamed.secret_replaced && renamed.provider.has_secret);
    assert_eq!(
        kind(declare_provider(&providers, &secrets, github(None, "Renamed", true), 3).await),
        AgentApiErrorKind::InvalidRequest
    );
    assert!(
        providers
            .read_credential_provider(&credentials::CredentialProviderId::new("github"))
            .await
            .expect("still there")
            .credential_secret
            .is_some()
    );
}

#[tokio::test(flavor = "current_thread")]
async fn a_change_to_a_kind_without_a_secret_drops_the_stored_key() {
    let providers = credentials::InMemoryCredentialProviderStore::new();
    let secrets = credentials::InMemorySecretStore::new();
    declare_provider(
        &providers,
        &secrets,
        router_put(Some("router-key"), "Router", false, false),
        1,
    )
    .await
    .expect("create with a key");
    let key = stored_secret_id(&providers).await.expect("key");

    let endpoint_only = CredentialProviderPutParams {
        vault: "6f9619ff-8b86-4011-b42d-00cf4fc964ff".to_owned(),
        config: api::CredentialProviderConfigInput::ModelEndpoint {
            endpoint: api::ModelEndpointConfig {
                base_url: "https://router.example/v1".to_owned(),
                headers: Default::default(),
                api_kinds: vec!["openai:completions".to_owned()],
            },
        },
        ..router_put(None, "Router", false, false)
    };
    let changed = declare_provider(&providers, &secrets, endpoint_only, 2)
        .await
        .expect("change the kind");
    assert!(changed.secret_replaced && !changed.provider.has_secret);
    assert!(secrets.read_secret(&key).await.is_err());
}

/// A secret store that lets another writer give the provider a key right
/// after this declaration stored its own, before it is written.
struct RacingProviderSecrets<'a> {
    inner: credentials::InMemorySecretStore,
    providers: &'a credentials::InMemoryCredentialProviderStore,
    stored: std::sync::Mutex<Vec<credentials::SecretId>>,
}

#[async_trait::async_trait]
impl credentials::SecretStore for RacingProviderSecrets<'_> {
    async fn put_secret(
        &self,
        record: credentials::PutSecretRecord,
    ) -> Result<credentials::SecretRecordMeta, credentials::CredentialRegistryError> {
        self.stored.lock().unwrap().push(record.secret_id.clone());
        let meta = self.inner.put_secret(record).await?;
        let current = self
            .providers
            .read_credential_provider(&credentials::CredentialProviderId::new("model:router"))
            .await?;
        let expected = current.credential_secret.clone();
        let raced = self
            .providers
            .replace_credential_provider(
                credentials::CredentialProviderRecord {
                    credential_secret: Some(credentials::SecretId::new("authsec_racer")),
                    ..current
                }
                .into(),
                expected.as_ref(),
            )
            .await?;
        assert!(raced.is_some(), "the other writer goes first");
        Ok(meta)
    }

    async fn read_secret(
        &self,
        secret_id: &credentials::SecretId,
    ) -> Result<
        (credentials::SecretRecordMeta, credentials::SecretValue),
        credentials::CredentialRegistryError,
    > {
        self.inner.read_secret(secret_id).await
    }

    async fn delete_secret(
        &self,
        secret_id: &credentials::SecretId,
    ) -> Result<(), credentials::CredentialRegistryError> {
        self.inner.delete_secret(secret_id).await
    }
}

#[tokio::test(flavor = "current_thread")]
async fn setting_a_first_provider_key_loses_to_a_concurrent_one_and_cleans_up() {
    let providers = credentials::InMemoryCredentialProviderStore::new();
    let plain = credentials::InMemorySecretStore::new();
    declare_provider(
        &providers,
        &plain,
        router_put(None, "Router", false, false),
        1,
    )
    .await
    .expect("create without a key");
    let secrets = RacingProviderSecrets {
        inner: credentials::InMemorySecretStore::new(),
        providers: &providers,
        stored: Default::default(),
    };

    let error = declare_provider(
        &providers,
        &secrets,
        router_put(Some("first-key"), "Router", false, false),
        2,
    )
    .await
    .expect_err("another writer set a key first");
    assert_eq!(error.kind, AgentApiErrorKind::Conflict);
    // The other writer's key stands, and this declaration's is removed.
    assert_eq!(
        stored_secret_id(&providers).await,
        Some(credentials::SecretId::new("authsec_racer"))
    );
    let ours = secrets.stored.lock().unwrap().clone();
    assert_eq!(ours.len(), 1);
    assert!(secrets.inner.read_secret(&ours[0]).await.is_err());
}

/// GitHub as an App installation sees it: one installation, and a token
/// minted for it on request.
struct OneInstallationGitHub {
    minted: std::sync::atomic::AtomicUsize,
}

#[async_trait::async_trait]
impl credentials::GitHubApiClient for OneInstallationGitHub {
    async fn list_installations(
        &self,
        _api_base_url: &str,
        _app_jwt: &credentials::SecretValue,
    ) -> Result<Vec<credentials::GitHubInstallation>, credentials::GitHubAppError> {
        Ok(vec![credentials::GitHubInstallation {
            installation_id: 678,
            account_login: Some("acme".to_owned()),
            repository_selection: Some("selected".to_owned()),
            permissions: serde_json::json!({"contents": "read"}),
        }])
    }

    async fn create_installation_token(
        &self,
        _api_base_url: &str,
        app_jwt: &credentials::SecretValue,
        installation_id: i64,
    ) -> Result<credentials::GitHubInstallationToken, credentials::GitHubAppError> {
        assert!(!app_jwt.expose().is_empty(), "minted with a signed app jwt");
        assert_eq!(installation_id, 678);
        self.minted
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(credentials::GitHubInstallationToken {
            token: credentials::SecretValue::new("ghs_installation"),
            expires_at_ms: i64::MAX,
        })
    }
}

#[tokio::test(flavor = "current_thread")]
async fn a_github_app_in_a_shared_vault_mints_for_a_universe_that_has_the_vault() {
    use crate::credential_vaults::{
        CredentialReference, VaultDirectory, resolve_reference_vault, testing::MemoryVaults,
    };

    let universe = uuid::Uuid::from_u128(1);
    let shared = uuid::Uuid::from_u128(10);
    let github = Arc::new(OneInstallationGitHub {
        minted: Default::default(),
    });
    let vaults = MemoryVaults::new();
    let team = vaults.shared_with_clients(
        shared,
        "team",
        Arc::new(
            credentials::HttpOAuthTokenClient::new().expect("an OAuth client that is never used"),
        ),
        github.clone(),
    );

    // The App and its key, declared in the shared vault.
    let key = include_str!("../../../../credentials/testdata/github_app_test_key.pem");
    let (draft, clear_secret) = github_api::credential_provider_put_draft(
        CredentialProviderPutParams {
            vault: "6f9619ff-8b86-4011-b42d-00cf4fc964ff".to_owned(),
            provider_id: "github".to_owned(),
            display_name: None,
            config: api::CredentialProviderConfigInput::GitHubApp {
                app_id: "12345".to_owned(),
                api_base_url: None,
            },
            secret: Some(key.to_owned()),
            clear_secret: false,
            dry_run: false,
            bindable: None,
        },
        1,
    )
    .expect("provider draft");
    github_api::declare_credential_provider(
        team.providers.as_ref(),
        team.secrets.as_ref(),
        draft,
        clear_secret,
        false,
        credentials_api::ProviderVault {
            vault_id: shared,
            bindable_default: false,
        },
    )
    .await
    .expect("declare the App");

    // The installation credential as the installation credential path drafts it:
    // brokered, so in a shared vault it needs its audience.
    let provider = team
        .providers
        .read_credential_provider(&credentials::CredentialProviderId::new("github"))
        .await
        .expect("the App");
    let installation = github
        .list_installations(
            "https://api.github.com",
            &credentials::SecretValue::new("jwt"),
        )
        .await
        .expect("installations")
        .remove(0);
    let credential = crate::gateway::request_context::with_request_context(
        crate::gateway::request_context::RequestContext::local(api::AccessScope::Deployment),
        async {
            github_api::github_installation_credential_draft(
                &provider,
                &installation,
                Some("cred_install".to_owned()),
                None,
                credentials::CredentialExposure::Brokered,
                2,
            )
        },
    )
    .await
    .expect("installation credential draft");
    credential
        .clone()
        .into_record()
        .validate_for_shared_vault()
        .expect("an installation credential carries the audience a shared vault requires");
    team.credentials
        .create_credential(credential)
        .await
        .expect("store the installation credential");

    // A universe that has the vault reaches the credential through it, named
    // or not, and the vault's own broker mints the installation token.
    vaults.attach(universe, &[shared]);
    let credential_id = credentials::CredentialId::new("cred_install");
    for named in [Some("team"), None] {
        assert_eq!(
            resolve_reference_vault(
                &vaults,
                universe,
                named,
                CredentialReference::Credential(&credential_id)
            )
            .await,
            Ok(shared),
            "{named:?}"
        );
    }
    let audience = credentials::TokenAudience::GitHubApi("https://api.github.com".to_owned());
    let token = vaults
        .vault(shared)
        .broker()
        .bearer_token(&credential_id, &audience)
        .await
        .expect("minted through the shared vault");
    assert_eq!(token.expose(), "ghs_installation");
    assert_eq!(github.minted.load(std::sync::atomic::Ordering::SeqCst), 1);
    // The universe's own vault holds no such credential.
    assert!(
        vaults
            .vault(universe)
            .broker()
            .bearer_token(&credential_id, &audience)
            .await
            .is_err()
    );
}

#[test]
fn a_shared_vault_refuses_a_model_provider_that_uses_a_sign_in_credential() {
    let sign_in =
        credentials::CredentialProviderConfig::ModelOAuth(credentials::ModelOAuthConfig {
            credential_id: credentials::CredentialId::new("cred_model"),
            audience: None,
            endpoint: None,
        });
    let api_key =
        credentials::CredentialProviderConfig::ModelApiKey(credentials::ModelApiKeyConfig {
            endpoint: None,
        });

    let error = credentials_api::refuse_model_oauth_in_shared_vault(true, &sign_in)
        .expect_err("refused in a shared vault");
    assert_eq!(error.kind, AgentApiErrorKind::InvalidRequest);
    // The same provider is fine in a universe's own vault, and an API key
    // provider is fine in either.
    credentials_api::refuse_model_oauth_in_shared_vault(false, &sign_in).expect("own vault");
    credentials_api::refuse_model_oauth_in_shared_vault(true, &api_key).expect("API key");
}
