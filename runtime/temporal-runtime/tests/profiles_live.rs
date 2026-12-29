//! Live coverage for profiles, sessions that use them, and the environments they name.

mod support;

use api::{
    AgentApiService, AgentConfig, AgentProfileInput, ContextEntryKindView, McpServerDeleteParams,
    McpServerInput, McpServerPutParams, McpServerStatus, ProfileCreateParams, ProfileDeleteParams,
    ProfileDocument, ProfileId, ProfileListParams, ProfilePutParams, ProfileReadParams,
    ProfileRevisionListParams, RemoteMcpApprovalPolicy, SessionProfile, SessionStartParams,
};
use harness::SessionId;
use support::live::{
    LIVE_TEST_LOCK, config_with_model, fake_worker_activities, final_assistant_text,
    live_workflow_handle, read_session_view, require_storage_live_env, run_with_live_worker,
    session_with, start_text_run, wait_for_environment_state, wait_for_terminal_run,
};
use temporal_runtime::{gateway::GatewayAgentApi, pg_store_from_env};
use temporalio_client::{Client, WorkflowTerminateOptions};

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Temporal + Postgres env"]
async fn temporal_live_profiles_are_saved_read_and_used_by_a_session() -> anyhow::Result<()> {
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
async fn temporal_live_a_session_moves_to_a_machine_that_can_be_used_and_no_other()
-> anyhow::Result<()> {
    let _lock = LIVE_TEST_LOCK.lock().await;
    let _ = dotenvy::dotenv();
    require_storage_live_env()?;

    let activities = fake_worker_activities().await?;
    run_with_live_worker(activities, run_environment_put_live_client).await
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Temporal + Postgres env"]
async fn temporal_live_a_profile_names_a_declared_environment_that_awaits_its_daemon()
-> anyhow::Result<()> {
    let _lock = LIVE_TEST_LOCK.lock().await;
    let _ = dotenvy::dotenv();
    require_storage_live_env()?;

    let activities = fake_worker_activities().await?;
    run_with_live_worker(activities, run_declared_environment_default_live_client).await
}

/// A fixed machine is declared before its daemon registers. A profile names it at once, and
/// a session started from the profile is on it while it is still waiting.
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
        profile: profile_on_a_machine(&profile_id, &model, &environment_id),
    })
    .await?;
    api.start_session(SessionStartParams {
        session_id: Some(session_id.to_string()),
        profile: Some(SessionProfile {
            profile_id: profile_id.clone(),
            revision: None,
            follow: true,
        }),
        ..Default::default()
    })
    .await?;
    assert_eq!(
        machine_of(&api, &session_id).await?.as_deref(),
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

async fn run_environment_put_live_client(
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
                variables: Default::default(),
                workspaces: Default::default(),
                network: None,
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

    let start = |session_id: &SessionId, environment_id: &str| SessionStartParams {
        environment: Some(machine(environment_id)),
        ..session_with(session_id, on_a_machine(&model))
    };
    let put = |environment: Option<api::SessionEnvironment>| api::SessionEnvironmentPutParams {
        session_id: session_id.to_string(),
        environment,
        expected_config_revision: None,
    };
    let run = async |text: &str| -> anyhow::Result<()> {
        let run = start_text_run(&api, &session_id, text).await?;
        let run = wait_for_terminal_run(&api, &session_id, &run.id).await?;
        assert_eq!(run.status, api::RunStatus::Completed);
        Ok(())
    };

    let elsewhere = SessionId::new(format!("closed-machine-{suffix}"));
    let refused = api
        .start_session(start(&elsewhere, &closed))
        .await
        .expect_err("start names a closed machine");
    assert_eq!(refused.kind, api::AgentApiErrorKind::InvalidRequest);

    api.start_session(start(&session_id, &first)).await?;
    assert_eq!(machine_of(&api, &session_id).await?, Some(first.clone()));

    // The next run is on the other machine, which may well still be provisioning.
    api.put_session_environment(put(Some(machine(&second))))
        .await?;
    assert_eq!(machine_of(&api, &session_id).await?, Some(first.clone()));
    run("on the second").await?;
    assert_eq!(machine_of(&api, &session_id).await?, Some(second.clone()));

    // A machine that cannot be used is the caller's mistake, missing or closed.
    for (environment_id, kind) in [
        (closed.as_str(), api::AgentApiErrorKind::InvalidRequest),
        ("env-that-does-not-exist", api::AgentApiErrorKind::NotFound),
    ] {
        let refused = api
            .put_session_environment(put(Some(machine(environment_id))))
            .await
            .expect_err("the put names a machine that cannot be used");
        assert_eq!(refused.kind, kind, "{refused:?}");
    }

    // A session can be without a machine, and changing something else beside a machine that
    // has since closed still goes through.
    api.put_session_environment(put(None)).await?;
    run("without a machine").await?;
    assert_eq!(machine_of(&api, &session_id).await?, None);
    api.put_session_environment(put(Some(machine(&second))))
        .await?;
    run("on the second again").await?;
    close(&second).await?;
    let mut config = on_a_machine(&model);
    support::live::limit_output(&mut config, 50);
    api.put_session_config(api::SessionConfigPutParams {
        session_id: session_id.to_string(),
        profile: None,
        config: Some(config),
        environment: None,
        expected_config_revision: None,
    })
    .await?;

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

fn on_a_machine(model: &harness::ModelSelection) -> AgentConfig {
    AgentConfig {
        environment_use: Some(api::EnvironmentUse {
            access: api::EnvironmentAccess::Read,
            instructions: false,
            skills: false,
            mcp_servers: false,
            agents: false,
        }),
        ..config_with_model(model)
    }
}

fn machine(environment_id: &str) -> api::SessionEnvironment {
    api::SessionEnvironment {
        environment_id: Some(environment_id.to_owned()),
        directory: None,
    }
}

fn profile_on_a_machine(
    profile_id: &ProfileId,
    model: &harness::ModelSelection,
    environment_id: &str,
) -> AgentProfileInput {
    AgentProfileInput {
        profile_id: profile_id.clone(),
        display_name: None,
        description: None,
        document: ProfileDocument {
            config: on_a_machine(model),
            environment: Some(machine(environment_id)),
            ..Default::default()
        },
    }
}

/// The machine that the session was configured with last.
async fn machine_of(
    api: &GatewayAgentApi,
    session_id: &SessionId,
) -> anyhow::Result<Option<String>> {
    let config = read_session_view(api, session_id).await?.active_config;
    Ok(config
        .and_then(|config| config.environment)
        .and_then(|environment| environment.environment_id))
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
            variables: Default::default(),
            workspaces: Default::default(),
            network: None,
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
        profile: profile_on_a_machine(&profile_id, &model, &environment_id),
    })
    .await?;
    let start = || {
        api.start_session(SessionStartParams {
            session_id: Some(session_id.to_string()),
            profile: Some(SessionProfile {
                profile_id: profile_id.clone(),
                revision: None,
                follow: true,
            }),
            ..Default::default()
        })
    };
    start().await?;
    start().await?;
    assert_eq!(
        machine_of(&api, &session_id).await?.as_deref(),
        Some(environment_id.as_str())
    );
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
                    config: AgentConfig {
                        instructions: Some(
                            "Use the profile instructions in this live test.".to_owned(),
                        ),
                        mcp_servers: vec![server_id.clone()],
                        tools: api::Tools {
                            timers: true,
                            ..Default::default()
                        },
                        ..Default::default()
                    },
                    ..Default::default()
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

    // A model that is named is checked with its options, before any session takes them.
    let mut impossible = config_with_model(&model);
    impossible.model.as_mut().unwrap().options.compaction =
        Some(api::CompactionPolicy::ProviderTriggered {
            compact_threshold_tokens: Some(1),
        });
    let refused = api
        .put_profile(ProfilePutParams {
            profile: AgentProfileInput {
                profile_id: profile_id.clone(),
                display_name: None,
                description: None,
                document: ProfileDocument {
                    config: impossible,
                    ..Default::default()
                },
            },
            expected_revision: None,
        })
        .await
        .expect_err("no provider compacts at one token");
    assert_eq!(refused.kind, api::AgentApiErrorKind::InvalidRequest);

    let read = api
        .read_profile(ProfileReadParams {
            profile_id: profile_id.clone(),
            revision: None,
        })
        .await?;
    assert_eq!(read.profile.revision, 2);
    let first = api
        .read_profile(ProfileReadParams {
            profile_id: profile_id.clone(),
            revision: Some(1),
        })
        .await?;
    assert_eq!(first.profile, created.profile);
    let page = api
        .list_profile_revisions(ProfileRevisionListParams {
            profile_id: profile_id.clone(),
            before: None,
            limit: Some(1),
        })
        .await?;
    assert_eq!(page.revisions.len(), 1);
    assert_eq!(page.revisions[0].revision, 2);
    assert_eq!(page.next_before, Some(2));
    let page = api
        .list_profile_revisions(ProfileRevisionListParams {
            profile_id: profile_id.clone(),
            before: page.next_before,
            limit: Some(1),
        })
        .await?;
    assert_eq!(page.revisions.len(), 1);
    assert_eq!(page.revisions[0].revision, 1);
    assert_eq!(page.next_before, None);
    let using = |follow: bool| SessionProfile {
        profile_id: profile_id.clone(),
        revision: None,
        follow,
    };
    let listed = api.list_profiles(ProfileListParams {}).await?;
    assert!(
        listed
            .profiles
            .iter()
            .any(|profile| profile.profile_id == profile_id)
    );

    api.start_session(SessionStartParams {
        session_id: Some(session_id.to_string()),
        profile: Some(using(false)),
        ..Default::default()
    })
    .await?;
    let session = read_session_view(&api, &session_id).await?;
    let config = session
        .active_config
        .as_ref()
        .expect("an active configuration");
    assert!(config.tools.timers && !config.tools.web_fetch);
    let status = session.config_status.as_ref().expect("its status");
    assert!(!status.pending);
    assert_eq!(status.applied.as_ref().unwrap().profile_revision, Some(2));
    assert_eq!(session.profile.as_ref().unwrap().revision, Some(2));
    assert_eq!(session.config, None);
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
            == Some("Instructions")),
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

    let instructions = async || -> anyhow::Result<Vec<Option<String>>> {
        let view = read_session_view(&api, &session_id).await?;
        Ok(view
            .active_context
            .entries
            .into_iter()
            .filter(|entry| matches!(&entry.kind, ContextEntryKindView::Instructions))
            .map(|entry| entry.preview)
            .collect())
    };
    let of_profile = [Some("Instructions".to_owned())];

    // Without instructions of its own, the session has those of the product again.
    api.put_session_config(api::SessionConfigPutParams {
        session_id: session_id.to_string(),
        profile: None,
        config: Some(AgentConfig::default()),
        environment: None,
        expected_config_revision: Some(1),
    })
    .await?;
    let run = start_text_run(&api, &session_id, "without a profile").await?;
    wait_for_terminal_run(&api, &session_id, &run.id).await?;
    let without = instructions().await?;
    assert!(without.len() == 1 && without != of_profile, "{without:?}");

    api.put_session_config(api::SessionConfigPutParams {
        session_id: session_id.to_string(),
        profile: Some(using(true)),
        config: None,
        environment: None,
        expected_config_revision: Some(2),
    })
    .await?;
    let run = start_text_run(&api, &session_id, "with the profile").await?;
    let run = wait_for_terminal_run(&api, &session_id, &run.id).await?;
    assert_eq!(instructions().await?, of_profile);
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
