//! Live coverage for profile CRUD, application, and independent environments.

mod support;

use api::{
    AgentApiService, AgentProfileInput, ContextEntryKindView, InlineAgentProfile, InputItem,
    McpServerDeleteParams, McpServerInput, McpServerPutParams, McpServerStatus, ProfileApplyParams,
    ProfileCreateParams, ProfileDeleteParams, ProfileDocument, ProfileId, ProfileInstructions,
    ProfileListParams, ProfilePutParams, ProfileReadParams, ProfileSource, RemoteMcpApprovalPolicy,
    RunStartParams, RunStartSource, SessionConfig, SessionStartParams,
};
use api_projection::model_to_api;
use harness::SessionId;
use support::live::{
    LIVE_TEST_LOCK, fake_worker_activities, final_assistant_text, live_workflow_handle,
    read_session_view, require_storage_live_env, run_with_live_worker, wait_for_environment_state,
    wait_for_terminal_run,
};
use temporal_runtime::{gateway::GatewayAgentApi, pg_store_from_env};
use temporalio_client::{Client, WorkflowTerminateOptions};

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Temporal + Postgres env"]
async fn temporal_live_profiles_create_start_and_apply_idempotently() -> anyhow::Result<()> {
    let _lock = LIVE_TEST_LOCK.lock().await;
    let _ = dotenvy::dotenv();
    require_storage_live_env()?;

    let activities = fake_worker_activities().await?;
    run_with_live_worker(activities, run_profiles_live_client).await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Temporal + Postgres env"]
async fn temporal_live_profile_selection_leaves_environment_lifecycle_independent()
-> anyhow::Result<()> {
    let _lock = LIVE_TEST_LOCK.lock().await;
    let _ = dotenvy::dotenv();
    require_storage_live_env()?;

    let activities = fake_worker_activities().await?;
    run_with_live_worker(activities, run_profile_environment_selection_live_client).await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Temporal + Postgres env"]
async fn temporal_live_a_put_can_swap_the_default_and_refuses_one_it_cannot_select()
-> anyhow::Result<()> {
    let _lock = LIVE_TEST_LOCK.lock().await;
    let _ = dotenvy::dotenv();
    require_storage_live_env()?;

    let activities = fake_worker_activities().await?;
    run_with_live_worker(activities, run_default_environment_put_live_client).await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Temporal + Postgres env"]
async fn temporal_live_a_profile_defaults_to_a_declared_environment_that_awaits_its_daemon()
-> anyhow::Result<()> {
    let _lock = LIVE_TEST_LOCK.lock().await;
    let _ = dotenvy::dotenv();
    require_storage_live_env()?;

    let activities = fake_worker_activities().await?;
    run_with_live_worker(activities, run_declared_environment_default_live_client).await
}

/// A fixed machine is declared before its daemon registers. A profile makes
/// it its default at once, and a session started from the profile selects
/// it while it is still waiting.
async fn run_declared_environment_default_live_client(
    client: Client,
    task_queue: String,
    session_id: SessionId,
) -> anyhow::Result<()> {
    let store = pg_store_from_env().await?;
    let model = support::live::openai_live_model();
    support::live::seed_agent_default(&store, &model).await?;
    let api = GatewayAgentApi::builder(client.clone(), store.clone())
        .with_task_queue(task_queue)
        .build();
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let key_id = format!("declared-default-{suffix}");
    let environment_id = format!("build-box-{suffix}");
    let profile_id = ProfileId::new(format!("live_declared_default_{suffix}"));

    api.create_environment_registration_key(api::EnvironmentRegistrationKeyCreateParams {
        registration_key_id: Some(key_id.clone()),
        display_name: "declared default live".to_owned(),
        identity_mode: api::EnvironmentIdentityModeView::Persistent,
        max_active_environments: None,
        ephemeral_disconnect_grace_ms: None,
        offline_close_after_ms: None,
        declared_only: true,
        expires_at_ms: None,
    })
    .await?;
    let declared = api
        .put_registered_environment(api::EnvironmentRegisteredPutParams {
            environment_id: environment_id.clone(),
            registration_key_id: key_id.clone(),
            name: "runner-0".to_owned(),
            display_name: Some("Build box".to_owned()),
            metadata: Default::default(),
        })
        .await?;
    assert!(declared.created);
    assert_eq!(
        declared.environment.status,
        api::EnvironmentStatusView::Away
    );

    api.create_profile(ProfileCreateParams {
        profile: profile_with_environments(
            &profile_id,
            &model,
            vec![api::EnvironmentAttachment {
                environment_id: Some(environment_id.clone()),
                inherit: false,
                default: true,
                access: api::EnvironmentAccess::Read,
                working_directory: None,
            }],
        ),
    })
    .await?;
    api.start_session(SessionStartParams {
        engine: None,
        access: None,
        session_id: Some(session_id.to_string()),
        display_name: None,
        metadata: Default::default(),
        config: None,
        delete_after_close_ms: None,
        profile: Some(ProfileSource::Named {
            profile_id: profile_id.clone(),
        }),
        integration: None,
    })
    .await?;
    assert_eq!(
        read_session_view(&api, &session_id)
            .await?
            .active_environment_id
            .as_deref(),
        Some(environment_id.as_str())
    );
    // Starting a session neither binds nor closes the waiting environment.
    let waiting = read_environment_view(&api, &environment_id).await?;
    assert_eq!(waiting.state, api::EnvironmentStateView::Open);
    assert!(matches!(
        waiting.source,
        api::EnvironmentSourceView::Registered {
            daemon_id: None,
            connected: false,
            ..
        }
    ));

    api.close_session(api::SessionCloseParams {
        session_id: session_id.to_string(),
        force: false,
    })
    .await?;
    api.delete_session(api::SessionDeleteParams {
        shared_only: false,
        soft_delete: false,
        session_id: session_id.to_string(),
        cascade: false,
    })
    .await?;
    api.delete_profile(ProfileDeleteParams { profile_id })
        .await?;
    let revoked = api
        .revoke_environment_registration_key(api::EnvironmentRegistrationKeyRevokeParams {
            registration_key_id: key_id,
            close_environments: true,
        })
        .await?;
    assert_eq!(revoked.closed_environment_ids, [environment_id]);
    Ok(())
}

async fn run_default_environment_put_live_client(
    client: Client,
    task_queue: String,
    session_id: SessionId,
) -> anyhow::Result<()> {
    use temporal_runtime::environments::fake_controller::{FAKE_TEMPLATE_ID, FakeController};

    let store = pg_store_from_env().await?;
    let model = support::live::openai_live_model();
    support::live::seed_agent_default(&store, &model).await?;
    let api = GatewayAgentApi::builder(client.clone(), store.clone())
        .with_task_queue(task_queue)
        .build();
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let provider_id = format!("fake-default-put-{suffix}");
    let controller = FakeController::start().await?;
    register_fake_provider(&store, &controller, &provider_id).await?;
    let create = async |name: &str| -> anyhow::Result<String> {
        Ok(api
            .create_environment(api::EnvironmentCreateParams {
                environment_id: None,
                request_id: format!("{name}-{suffix}"),
                provider_id: provider_id.clone(),
                template_id: FAKE_TEMPLATE_ID.into(),
                display_name: None,
                metadata: Default::default(),
                idle: None,
            })
            .await?
            .environment
            .environment_id
            .to_string())
    };
    let close = async |environment_id: &str| -> anyhow::Result<()> {
        api.close_environment(api::EnvironmentCloseParams {
            environment_id: environment_id.into(),
        })
        .await?;
        wait_for_environment_state(&api, environment_id, api::EnvironmentStateView::Closed).await?;
        Ok(())
    };
    let first = create("first").await?;
    let second = create("second").await?;
    let closed = create("closed").await?;
    close(&closed).await?;

    let attaching = |attachments: &[(&str, bool)]| SessionConfig {
        model: Some(model_to_api(&model)),
        features: Some(api::FeaturesConfig {
            environments: Some(api::EnvironmentsFeature {
                version: api::CURRENT_FEATURE_VERSION,
                selection: false,
                prompts: None,
                skills: None,
                environments: attachments
                    .iter()
                    .map(|(environment_id, default)| api::EnvironmentAttachment {
                        environment_id: Some((*environment_id).into()),
                        inherit: false,
                        default: *default,
                        access: api::EnvironmentAccess::Read,
                        working_directory: None,
                    })
                    .collect(),
            }),
            ..Default::default()
        }),
        ..Default::default()
    };
    let start = |session_id: Option<String>, config: api::SessionConfig| SessionStartParams {
        engine: None,
        access: None,
        session_id,
        display_name: None,
        metadata: Default::default(),
        config: Some(config.into()),
        delete_after_close_ms: None,
        profile: None,
        integration: None,
    };
    let put = |config: api::SessionConfig| api::SessionConfigPutParams {
        session_id: session_id.to_string(),
        expected_config_revision: None,
        config: config.into(),
    };
    let active = async || -> anyhow::Result<Option<String>> {
        Ok(read_session_view(&api, &session_id)
            .await?
            .active_environment_id
            .map(|id| id.to_string()))
    };

    let refused = api
        .start_session(start(None, attaching(&[(&closed, true)])))
        .await
        .expect_err("start names a closed default");
    assert_eq!(refused.kind, api::AgentApiErrorKind::InvalidRequest);

    api.start_session(start(
        Some(session_id.to_string()),
        attaching(&[(&first, true)]),
    ))
    .await?;
    assert_eq!(active().await?.as_deref(), Some(first.as_str()));

    // A swap lands on the new default in one call, on a machine that may well still
    // be provisioning.
    api.put_session_config(put(attaching(&[(&second, true)])))
        .await?;
    assert_eq!(active().await?.as_deref(), Some(second.as_str()));

    // A default that cannot be selected is the caller's mistake, missing or closed.
    for default in [closed.as_str(), "env-that-does-not-exist"] {
        let refused = api
            .put_session_config(put(attaching(&[(&second, false), (default, true)])))
            .await
            .expect_err("the put changes the default to an unselectable machine");
        assert_eq!(
            refused.kind,
            api::AgentApiErrorKind::InvalidRequest,
            "{refused:?}"
        );
    }

    // An unchanged default never reactivates after a deliberate deactivation.
    api.deactivate_session_environment(api::SessionEnvironmentDeactivateParams {
        session_id: session_id.to_string(),
    })
    .await?;
    api.put_session_config(put(attaching(&[(&second, true), (&first, false)])))
        .await?;
    assert_eq!(active().await?, None);

    // A save beside a default that has since closed still goes through.
    close(&second).await?;
    let mut edited = attaching(&[(&second, true), (&first, false)]);
    edited.limits = Some(api::LimitsConfig {
        max_turns: Some(50),
    });
    api.put_session_config(put(edited)).await?;

    api.close_session(api::SessionCloseParams {
        session_id: session_id.to_string(),
        force: true,
    })
    .await?;
    close(&first).await?;
    delete_fake_provider(&store, &provider_id).await
}

/// Registers the fake controller as a provider bound to this universe,
/// directly through the store: the deployment API is deployment-scoped and
/// these tests drive one universe's gateway.
async fn register_fake_provider(
    store: &store_pg::PgStore,
    controller: &temporal_runtime::environments::fake_controller::FakeController,
    provider_id: &str,
) -> anyhow::Result<()> {
    use environments::{
        EnvironmentEndpoint, EnvironmentProviderBindingStore, EnvironmentProviderId,
        EnvironmentProviderStore, ProviderCredentialChange, PutEnvironmentProvider,
        PutEnvironmentProviderBinding,
    };

    store
        .put_provider(PutEnvironmentProvider {
            provider_id: EnvironmentProviderId::new(provider_id),
            display_name: Some("Live fake provider".to_owned()),
            controller_endpoint: EnvironmentEndpoint::parse(controller.controller_url())?,
            data_route_base: None,
            credential: match controller.credential() {
                Some(credential) => {
                    ProviderCredentialChange::Set(credentials::SecretValue::new(credential))
                }
                None => ProviderCredentialChange::Keep,
            },
            updated_at_ms: 1,
            available_to_all_universes: Some(false),
        })
        .await?;
    store
        .put_provider_binding(PutEnvironmentProviderBinding {
            universe_id: store.config().universe_id,
            provider_id: EnvironmentProviderId::new(provider_id),
            updated_at_ms: 1,
        })
        .await?;
    Ok(())
}

async fn delete_fake_provider(store: &store_pg::PgStore, provider_id: &str) -> anyhow::Result<()> {
    use environments::{
        EnvironmentProviderBindingStore, EnvironmentProviderId, EnvironmentProviderStore,
    };

    let provider_id = EnvironmentProviderId::new(provider_id);
    store
        .delete_provider_binding(store.config().universe_id, &provider_id)
        .await?;
    store.delete_provider(&provider_id).await?;
    Ok(())
}

fn profile_with_environments(
    profile_id: &ProfileId,
    model: &harness::ModelSelection,
    environments: Vec<api::EnvironmentAttachment>,
) -> AgentProfileInput {
    AgentProfileInput {
        profile_id: profile_id.clone(),
        display_name: None,
        description: None,
        document: ProfileDocument {
            config: Some(SessionConfig {
                model: Some(model_to_api(model)),
                features: Some(api::FeaturesConfig {
                    environments: Some(api::EnvironmentsFeature {
                        version: api::CURRENT_FEATURE_VERSION,
                        selection: false,
                        prompts: None,
                        skills: None,
                        environments,
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        },
    }
}

/// Closing and deleting a session never closes its selected environment.
async fn run_profile_environment_selection_live_client(
    client: Client,
    task_queue: String,
    session_id: SessionId,
) -> anyhow::Result<()> {
    use std::collections::BTreeMap;

    use temporal_runtime::environments::fake_controller::{FAKE_TEMPLATE_ID, FakeController};

    let store = pg_store_from_env().await?;
    let model = support::live::openai_live_model();
    support::live::seed_agent_default(&store, &model).await?;
    let api = GatewayAgentApi::builder(client.clone(), store.clone())
        .with_task_queue(task_queue)
        .build();
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let provider_id = format!("fake-profile-{suffix}");
    let profile_id = ProfileId::new(format!("live_selection_{suffix}"));

    let controller = FakeController::start().await?;
    register_fake_provider(&store, &controller, &provider_id).await?;

    // The caller chooses the environment's id. A retry of the request
    // returns the same environment; the id is otherwise taken.
    let chosen_id = format!("independent-{suffix}");
    let create = |request_id: String, environment_id: &str| {
        api.create_environment(api::EnvironmentCreateParams {
            environment_id: Some(environment_id.to_owned()),
            request_id,
            provider_id: provider_id.clone(),
            template_id: FAKE_TEMPLATE_ID.into(),
            display_name: None,
            metadata: BTreeMap::new(),
            idle: None,
        })
    };
    let environment = create(format!("independent-{suffix}"), &chosen_id)
        .await?
        .environment;
    let environment_id = environment.environment_id.clone();
    assert_eq!(environment_id, chosen_id);
    assert_eq!(
        create(format!("independent-{suffix}"), &chosen_id)
            .await?
            .environment
            .environment_id,
        chosen_id
    );
    for (request_id, environment_id) in [
        (format!("independent-{suffix}"), format!("other-{suffix}")),
        (format!("independent-2-{suffix}"), chosen_id.clone()),
    ] {
        assert_eq!(
            create(request_id, &environment_id).await.unwrap_err().kind,
            api::AgentApiErrorKind::Conflict
        );
    }
    api.create_profile(ProfileCreateParams {
        profile: profile_with_environments(
            &profile_id,
            &model,
            vec![api::EnvironmentAttachment {
                environment_id: Some(environment_id.clone()),
                inherit: false,
                default: true,
                access: api::EnvironmentAccess::Read,
                working_directory: None,
            }],
        ),
    })
    .await?;
    let start = || {
        api.start_session(SessionStartParams {
            engine: None,
            access: None,
            session_id: Some(session_id.to_string()),
            display_name: None,
            metadata: Default::default(),
            config: None,
            delete_after_close_ms: None,
            profile: Some(ProfileSource::Named {
                profile_id: profile_id.clone(),
            }),
            integration: None,
        })
    };
    start().await?;
    start().await?;
    assert_eq!(
        read_session_view(&api, &session_id)
            .await?
            .active_environment_id
            .as_deref(),
        Some(environment_id.as_str())
    );
    let applied = api
        .apply_profile(ProfileApplyParams {
            session_id: session_id.to_string(),
            profile: ProfileSource::Named {
                profile_id: profile_id.clone(),
            },
            expected_config_revision: None,
            expected_tools_revision: None,
        })
        .await?;
    assert!(!applied.applied.active_environment_changed);
    wait_for_environment_state(&api, &environment_id, api::EnvironmentStateView::Open).await?;
    api.close_session(api::SessionCloseParams {
        session_id: session_id.to_string(),
        force: false,
    })
    .await?;
    api.reconcile_environments_once().await?;
    assert_eq!(
        read_environment_view(&api, &environment_id).await?.state,
        api::EnvironmentStateView::Open
    );
    api.delete_session(api::SessionDeleteParams {
        shared_only: false,
        soft_delete: false,
        session_id: session_id.to_string(),
        cascade: false,
    })
    .await?;
    api.reconcile_environments_once().await?;
    assert_eq!(
        read_environment_view(&api, &environment_id).await?.state,
        api::EnvironmentStateView::Open
    );
    api.close_environment(api::EnvironmentCloseParams {
        environment_id: environment_id.clone(),
    })
    .await?;
    wait_for_environment_state(&api, &environment_id, api::EnvironmentStateView::Closed).await?;
    api.delete_profile(ProfileDeleteParams { profile_id })
        .await?;
    delete_fake_provider(&store, &provider_id).await
}

async fn read_environment_view(
    api: &GatewayAgentApi,
    environment_id: &str,
) -> anyhow::Result<api::EnvironmentView> {
    Ok(api
        .read_environment(api::EnvironmentReadParams {
            environment_id: environment_id.to_owned(),
        })
        .await?
        .environment)
}

async fn run_profiles_live_client(
    client: Client,
    task_queue: String,
    session_id: SessionId,
) -> anyhow::Result<()> {
    let store = pg_store_from_env().await?;
    let model = support::live::openai_live_model();
    support::live::seed_agent_default(&store, &model).await?;
    let api = GatewayAgentApi::builder(client.clone(), store)
        .with_task_queue(task_queue)
        .build();
    let profile_id = ProfileId::new(format!("live_profile_{}", uuid::Uuid::new_v4().simple()));
    let server_id = format!("profile_crm_{}", uuid::Uuid::new_v4().simple());

    api.put_mcp_server(McpServerPutParams {
        server: McpServerInput {
            server_id: server_id.clone(),
            display_name: Some("Profile CRM".to_owned()),
            server_url: format!("https://{server_id}.example.com/mcp"),
            default_server_label: "profile_crm".to_owned(),
            description: Some("Profile live MCP server".to_owned()),
            allowed_tools: Some(vec!["lookup_customer".to_owned()]),
            execution: api::RemoteMcpExecution::Provider,
            exposure: api::RemoteMcpExposure::Inject,
            approval: RemoteMcpApprovalPolicy::Never,
            defer_loading: Some(true),
            allow_private_network: false,
            auth_policy: api::McpServerAuthPolicy::None,
            credential: None,
            headers: Default::default(),
            status: McpServerStatus::Active,
        },
        expected_revision: None,
    })
    .await?;

    let created = api
        .create_profile(ProfileCreateParams {
            profile: AgentProfileInput {
                profile_id: profile_id.clone(),
                display_name: Some("Live profile".to_owned()),
                description: Some("Initial live profile".to_owned()),
                document: ProfileDocument {
                    metadata: Default::default(),
                    config: Some(SessionConfig {
                        features: Some(api::FeaturesConfig {
                            mcp: Some(api::McpFeature {
                                environment: None,
                                version: api::CURRENT_FEATURE_VERSION,
                                servers: vec![api::McpServerAttachment {
                                    server_id: server_id.clone(),
                                    tools: None,
                                }],
                            }),
                            timers: Some(api::TimersFeature {
                                version: api::CURRENT_FEATURE_VERSION,
                            }),
                            ..api::FeaturesConfig::default()
                        }),
                        ..SessionConfig::default()
                    }),
                    instructions: Some(ProfileInstructions::Text {
                        text: "Use the profile instructions in this live test.".to_owned(),
                    }),
                    retention: None,
                },
            },
        })
        .await?;
    assert_eq!(created.profile.profile_id, profile_id);
    assert_eq!(created.profile.revision, 1);

    // Full-document put: re-send the created profile with a new description.
    let mut updated_input = AgentProfileInput {
        profile_id: profile_id.clone(),
        display_name: created.profile.display_name.clone(),
        description: created.profile.description.clone(),
        document: created.profile.document.clone(),
    };
    updated_input.description = Some("Updated live profile".to_owned());
    let updated = api
        .put_profile(ProfilePutParams {
            profile: updated_input,
            expected_revision: Some(1),
        })
        .await?;
    assert_eq!(updated.profile.revision, 2);
    assert_eq!(
        updated.profile.description.as_deref(),
        Some("Updated live profile")
    );

    let read = api
        .read_profile(ProfileReadParams {
            profile_id: profile_id.clone(),
        })
        .await?;
    assert_eq!(read.profile.revision, 2);
    let listed = api.list_profiles(ProfileListParams {}).await?;
    assert!(
        listed
            .profiles
            .iter()
            .any(|profile| profile.profile_id == profile_id)
    );

    api.start_session(SessionStartParams {
        engine: None,
        access: None,
        metadata: Default::default(),
        session_id: Some(session_id.as_str().to_owned()),
        display_name: None,
        config: Some(
            SessionConfig {
                model: Some(model_to_api(&model)),
                ..SessionConfig::default()
            }
            .into(),
        ),
        delete_after_close_ms: None,
        profile: Some(ProfileSource::Named {
            profile_id: profile_id.clone(),
        }),
        integration: None,
    })
    .await?;
    let session = read_session_view(&api, &session_id).await?;
    let config = session
        .config
        .as_ref()
        .and_then(api::SessionConfigDocument::as_core)
        .expect("native session config");
    let features = config.features.as_ref().expect("session features");
    assert!(features.timers.is_some());
    assert!(features.web.is_none());
    assert_eq!(
        session
            .active_context
            .entries
            .iter()
            .filter(|entry| matches!(&entry.kind, ContextEntryKindView::Instructions))
            .count(),
        1,
        "profile instructions should replace the product fallback"
    );
    assert!(
        session.active_context.entries.iter().any(|entry| matches!(
            &entry.kind,
            ContextEntryKindView::Instructions
        ) && entry.preview.as_deref()
            == Some("Profile instructions")),
        "profile instructions should be projected"
    );

    let mcp_tools: Vec<_> = session
        .active_tools
        .tools
        .iter()
        .filter(|tool| matches!(tool.kind, api::ToolKindView::RemoteMcp { .. }))
        .collect();
    assert_eq!(mcp_tools.len(), 1);
    assert_eq!(mcp_tools[0].tool_id, "mcp_profile_crm");
    let api::ToolKindView::RemoteMcp { server_label, .. } = &mcp_tools[0].kind else {
        panic!("expected remote MCP tool kind");
    };
    assert_eq!(server_label, "profile_crm");

    let applied = api
        .apply_profile(ProfileApplyParams {
            session_id: session_id.as_str().to_owned(),
            profile: ProfileSource::Named {
                profile_id: profile_id.clone(),
            },
            expected_config_revision: Some(session.config_revision),
            expected_tools_revision: Some(session.active_tools.revision),
        })
        .await?;
    assert!(!applied.applied.config_changed);
    assert!(!applied.applied.instructions_changed);
    assert!(!applied.applied.active_environment_changed);

    let cleared = api
        .apply_profile(ProfileApplyParams {
            session_id: session_id.as_str().to_owned(),
            profile: ProfileSource::Inline {
                profile: Box::new(InlineAgentProfile {
                    display_name: Some("No profile instructions".to_owned()),
                    description: None,
                    document: ProfileDocument::default(),
                }),
            },
            expected_config_revision: Some(applied.session.config_revision),
            expected_tools_revision: Some(session.active_tools.revision),
        })
        .await?;
    assert!(cleared.applied.instructions_changed);
    let cleared_view = read_session_view(&api, &session_id).await?;
    let cleared_instructions = cleared_view
        .active_context
        .entries
        .iter()
        .filter(|entry| matches!(&entry.kind, ContextEntryKindView::Instructions))
        .collect::<Vec<_>>();
    assert_eq!(cleared_instructions.len(), 1);
    assert_ne!(
        cleared_instructions[0].preview.as_deref(),
        Some("Profile instructions")
    );

    let restored = api
        .apply_profile(ProfileApplyParams {
            session_id: session_id.as_str().to_owned(),
            profile: ProfileSource::Named {
                profile_id: profile_id.clone(),
            },
            expected_config_revision: Some(cleared.session.config_revision),
            expected_tools_revision: Some(cleared_view.active_tools.revision),
        })
        .await?;
    assert!(restored.applied.instructions_changed);
    let restored_view = read_session_view(&api, &session_id).await?;
    assert_eq!(
        restored_view
            .active_context
            .entries
            .iter()
            .filter(|entry| matches!(&entry.kind, ContextEntryKindView::Instructions))
            .count(),
        1
    );

    let run = api
        .start_run(RunStartParams {
            notify_on_terminal: None,
            submission_id: None,
            session_id: session_id.as_str().to_owned(),
            source: RunStartSource::Input {
                items: vec![InputItem::Text {
                    provenance_ref: None,
                    origin: None,
                    text: "run after profile start".to_owned(),
                }],
            },
            config: None,
        })
        .await?;
    let run = wait_for_terminal_run(&api, &session_id, &run.run.id).await?;
    let output = final_assistant_text(&run).expect("assistant output");
    assert!(output.contains("Fake agent completed run"));

    api.delete_profile(ProfileDeleteParams { profile_id })
        .await?;
    api.delete_mcp_server(McpServerDeleteParams { server_id })
        .await?;

    let handle = live_workflow_handle(&client, &session_id)?;
    let _ = handle
        .terminate(
            WorkflowTerminateOptions::builder()
                .reason("agent profile live test cleanup")
                .build(),
        )
        .await;
    Ok(())
}
