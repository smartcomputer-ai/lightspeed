//! Live environment provider acceptance tests.
//!
//! These use the fake controller, served on loopback and registered like
//! any provider, with real Postgres and the real reconciler. They cover the
//! provider seams without requiring an Incus installation: create until
//! accepted and opened by one handshake, close until gone, the
//! synchronous power and ingress pass-throughs, wake on a data route dial,
//! the display sweep's provider-ended close, and per-row backoff while a
//! provider is down. The separate Incus live smoke test owns backend
//! connectivity and topology.

mod support;

use std::{collections::BTreeMap, sync::Arc, time::Duration};

use api::{
    AgentApiService, DeploymentApiService, DeploymentEnvironmentProviderDeleteParams,
    DeploymentEnvironmentProviderPutParams, DeploymentProviderBindingDeleteParams,
    DeploymentProviderBindingPutParams, DeploymentUniverseCreateParams, EnvironmentCloseParams,
    EnvironmentCloseReasonView, EnvironmentCreateParams, EnvironmentIngressPutParams,
    EnvironmentListParams, EnvironmentPowerPutParams, EnvironmentPowerStateView,
    EnvironmentSourceView, EnvironmentStateView, EnvironmentStatusView,
    EnvironmentTemplateListParams, EnvironmentView,
};
use environment_client::conformance::data_route::expect_refusal;
use environment_protocol::{
    control::target::TargetOwner,
    ids::{EnvironmentId as ProtocolEnvironmentId, ProviderTargetId, UniverseId},
    routes::{DataRouteBase, DataRouteRefusal, provider_data_route},
};
use environments::EnvironmentStore;
use support::live::wait_for_environment_state;
use temporal_runtime::{
    DeploymentStores, UniverseRuntime,
    environments::fake_controller::{
        FAKE_INGRESS_ENDPOINT, FAKE_TEMPLATE_ID, FakeController, FakeControllerOptions,
    },
    gateway::{
        GatewayAgentApi, GatewayDeploymentApi,
        request_context::{RequestContext, with_request_context as calling},
    },
};
use temporal_workflow::{TemporalConnectionConfig, connect_temporal};
use uuid::Uuid;

async fn live_runtime(name: &str) -> anyhow::Result<(Arc<UniverseRuntime>, sqlx::PgPool)> {
    let client = connect_temporal(&TemporalConnectionConfig::from_env()?).await?;
    let stores = DeploymentStores::from_env().await?;
    let pool = stores.pool().clone();
    let runtime = Arc::new(
        UniverseRuntime::new(
            client,
            format!("{name}-{}", Uuid::new_v4().simple()),
            Some("http://127.0.0.1:18080".to_owned()),
            stores,
        )?
        .with_external_environments(false),
    );
    Ok((runtime, pool))
}

fn deployment_caller() -> RequestContext {
    RequestContext::local(api::AccessScope::Deployment)
}

fn universe_caller(universe_id: Uuid) -> RequestContext {
    RequestContext::local(api::AccessScope::Universe { universe_id })
}

/// Create a universe, register `controller` as `provider_id` and bind it.
async fn provider_universe(
    operator: &GatewayDeploymentApi,
    universe_id: Uuid,
    provider_id: &str,
    controller: &FakeController,
) -> anyhow::Result<()> {
    calling(
        deployment_caller(),
        operator.create_universe(DeploymentUniverseCreateParams {
            vaults: Vec::new(),
            handle: None,
            universe_id: universe_id.to_string(),
            metadata: Default::default(),
            protected: false,
            expires_at_ms: None,
        }),
    )
    .await?;
    calling(
        deployment_caller(),
        operator.put_environment_provider(DeploymentEnvironmentProviderPutParams {
            provider_id: provider_id.to_owned(),
            display_name: Some("Live fake provider".to_owned()),
            controller_endpoint: controller.controller_url().to_owned(),
            data_route_base: None,
            credential: controller.credential().map(str::to_owned),
            clear_credential: false,
        }),
    )
    .await?;
    calling(
        deployment_caller(),
        operator.put_environment_provider_binding(DeploymentProviderBindingPutParams {
            universe: universe_id.to_string(),
            provider_id: provider_id.to_owned(),
        }),
    )
    .await?;
    Ok(())
}

/// Remove what [`provider_universe`] made, best effort.
async fn cleanup(
    runtime: &UniverseRuntime,
    operator: &GatewayDeploymentApi,
    pool: &sqlx::PgPool,
    universe_id: Uuid,
    provider_id: &str,
) {
    let _ = calling(
        deployment_caller(),
        operator.delete_environment_provider_binding(DeploymentProviderBindingDeleteParams {
            universe: universe_id.to_string(),
            provider_id: provider_id.to_owned(),
        }),
    )
    .await;
    runtime.evict(universe_id).await;
    let _ = store_pg::delete_universe(pool, universe_id).await;
    let _ = calling(
        deployment_caller(),
        operator.delete_environment_provider(DeploymentEnvironmentProviderDeleteParams {
            provider_id: provider_id.to_owned(),
        }),
    )
    .await;
}

fn create_params(request_id: &str, provider_id: &str) -> EnvironmentCreateParams {
    EnvironmentCreateParams {
        request_id: request_id.to_owned(),
        environment_id: None,
        provider_id: provider_id.to_owned(),
        template_id: FAKE_TEMPLATE_ID.to_owned(),
        display_name: Some("Provisioned live VM".to_owned()),
        metadata: BTreeMap::new(),
        idle: None,
        variables: Default::default(),
        workspaces: Default::default(),
        network: None,
    }
}

/// Poll a read until `done` holds, with the background reconciler doing
/// the work.
async fn wait_for(
    api: &GatewayAgentApi,
    environment_id: &str,
    what: &str,
    done: impl Fn(&EnvironmentView) -> bool,
) -> anyhow::Result<EnvironmentView> {
    let started = std::time::Instant::now();
    loop {
        let environment = api
            .read_environment(api::EnvironmentReadParams {
                environment_id: environment_id.to_owned(),
            })
            .await?
            .environment;
        if done(&environment) {
            return Ok(environment);
        }
        if started.elapsed() > Duration::from_secs(15) {
            anyhow::bail!(
                "timed out waiting for environment {environment_id} to {what}; it is {:?} ({:?})",
                environment.state,
                environment.state_message
            );
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn target_id(environment: &EnvironmentView) -> Option<String> {
    match &environment.source {
        EnvironmentSourceView::Provisioned { target_id, .. } => target_id.clone(),
        _ => None,
    }
}

fn public_endpoint(environment: &EnvironmentView) -> Option<String> {
    match &environment.source {
        EnvironmentSourceView::Provisioned {
            public_endpoint, ..
        } => public_endpoint.clone(),
        _ => None,
    }
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Temporal + Postgres env"]
async fn environment_provider_lifecycle_round_trip() -> anyhow::Result<()> {
    let _ = dotenvy::dotenv();
    require_live_env()?;
    let (runtime, pool) = live_runtime("environment-provider-live").await?;
    let operator = GatewayDeploymentApi::new(runtime.clone());
    let suffix = Uuid::new_v4().simple().to_string();
    let guarded_id = format!("fake-live-{suffix}");
    let open_id = format!("fake-open-{suffix}");
    let universe_a = Uuid::new_v4();
    let universe_b = Uuid::new_v4();
    let guarded = FakeController::start().await?;
    let open = FakeController::start_with(FakeControllerOptions {
        credential: false,
        ..FakeControllerOptions::default()
    })
    .await?;
    let reconciler = tokio::spawn(runtime.clone().run_environment_reconciler());

    let result = async {
        provider_universe(&operator, universe_a, &guarded_id, &guarded).await?;
        provider_universe(&operator, universe_b, &open_id, &open).await?;

        let replace = |provider_ids| {
            calling(
                deployment_caller(),
                operator.replace_environment_provider_bindings(
                    api::DeploymentProviderBindingsReplaceParams {
                        universe: universe_a.to_string(),
                        provider_ids,
                    },
                ),
            )
        };
        let original = replace(vec![guarded_id.clone(), guarded_id.clone()]).await?;
        assert_eq!(original.bindings.len(), 1);
        assert_eq!(original.bindings[0].provider_id, guarded_id);
        let missing = replace(vec![format!("missing-{suffix}")])
            .await
            .unwrap_err();
        assert_eq!(missing.kind, api::AgentApiErrorKind::NotFound);
        assert_eq!(replace(vec![guarded_id.clone()]).await?, original);

        // Registration ran the handshake; nothing it advertised is stored,
        // and the data route base is derived from the controller endpoint.
        let read = |provider_id: String| {
            calling(
                deployment_caller(),
                operator.read_environment_provider(api::DeploymentEnvironmentProviderReadParams {
                    provider_id,
                }),
            )
        };
        let guarded_view = read(guarded_id.clone()).await?.provider;
        assert!(guarded_view.has_credential);
        assert_eq!(guarded_view.data_route_base, None);
        let effective = guarded_view
            .effective_data_route_base
            .clone()
            .expect("a ws:// controller has a derivable data route base");
        assert!(effective.ends_with("/routes"), "{effective}");
        assert!(!read(open_id.clone()).await?.provider.has_credential);
        // A controller URL that names no controller is refused outright, and
        // so is a guarded controller registered without its credential.
        for (controller_endpoint, credential) in [
            (
                guarded.controller_url().replace("/control", "/elsewhere"),
                guarded.credential().map(str::to_owned),
            ),
            (guarded.controller_url().to_owned(), None),
        ] {
            let refused = calling(
                deployment_caller(),
                operator.put_environment_provider(DeploymentEnvironmentProviderPutParams {
                    provider_id: format!("{guarded_id}-refused"),
                    display_name: None,
                    controller_endpoint,
                    data_route_base: None,
                    credential,
                    clear_credential: false,
                }),
            )
            .await
            .expect_err("a definitive handshake refusal is refused");
            assert_eq!(refused.kind, api::AgentApiErrorKind::InvalidRequest);
        }
        let exclusive = calling(
            deployment_caller(),
            operator.put_environment_provider(DeploymentEnvironmentProviderPutParams {
                provider_id: guarded_id.clone(),
                display_name: None,
                controller_endpoint: guarded.controller_url().to_owned(),
                data_route_base: None,
                credential: Some("token".to_owned()),
                clear_credential: true,
            }),
        )
        .await
        .expect_err("credential and clearCredential exclude each other");
        assert_eq!(exclusive.kind, api::AgentApiErrorKind::InvalidRequest);

        let state_a = runtime.state_for(universe_a).await?;
        let state_b = runtime.state_for(universe_b).await?;
        let caller_a = universe_caller(universe_a);
        let caller_b = universe_caller(universe_b);
        let api_a = state_a.api.as_ref();
        let api_b = state_b.api.as_ref();

        let templates = calling(
            caller_a.clone(),
            api_a.list_environment_templates(EnvironmentTemplateListParams {
                provider_id: Some(guarded_id.clone()),
            }),
        )
        .await?
        .templates;
        assert_eq!(templates.len(), 1);
        assert_eq!(templates[0].template_id, FAKE_TEMPLATE_ID);
        assert_eq!(templates[0].provider_id, guarded_id);
        assert_eq!(templates[0].power_states.len(), 4);
        assert!(templates[0].public_ingress);

        // Create until accepted, open after one handshake.
        let created = calling(
            caller_a.clone(),
            api_a.create_environment(create_params(&format!("create-{suffix}"), &guarded_id)),
        )
        .await?
        .environment;
        assert_eq!(created.state, EnvironmentStateView::Provisioning);
        let retried = calling(
            caller_a.clone(),
            api_a.create_environment(create_params(&format!("create-{suffix}"), &guarded_id)),
        )
        .await?
        .environment;
        assert_eq!(retried.environment_id, created.environment_id);
        let environment_id = created.environment_id.clone();
        let opened = calling(
            caller_a.clone(),
            wait_for(api_a, &environment_id, "open", |environment| {
                environment.state == EnvironmentStateView::Open
            }),
        )
        .await?;
        assert_eq!(opened.status, EnvironmentStatusView::Ready);
        assert_eq!(
            opened.daemon.as_ref().map(|daemon| daemon.protocol_version),
            Some(environment_protocol::ENVD_PROTOCOL_VERSION)
        );
        let target = target_id(&opened).expect("an open environment has a target");

        // A provider without a credential works the same way.
        let open_created = calling(
            caller_b.clone(),
            api_b.create_environment(create_params(&format!("open-{suffix}"), &open_id)),
        )
        .await?
        .environment;
        calling(
            caller_b.clone(),
            wait_for(api_b, &open_created.environment_id, "open", |environment| {
                environment.state == EnvironmentStateView::Open
            }),
        )
        .await?;

        // Pages of one; each universe sees only its own environments.
        let second = calling(
            caller_a.clone(),
            api_a.create_environment(create_params(&format!("second-{suffix}"), &guarded_id)),
        )
        .await?
        .environment;
        calling(
            caller_a.clone(),
            wait_for(api_a, &second.environment_id, "open", |environment| {
                environment.state == EnvironmentStateView::Open
            }),
        )
        .await?;
        let first_page = calling(
            caller_a.clone(),
            api_a.list_environments(EnvironmentListParams {
                limit: Some(1),
                ..EnvironmentListParams::default()
            }),
        )
        .await?;
        assert_eq!(first_page.environments.len(), 1);
        assert!(first_page.next_after.is_some());
        let next_page = calling(
            caller_a.clone(),
            api_a.list_environments(EnvironmentListParams {
                limit: Some(1),
                after: first_page.next_after.clone(),
                ..EnvironmentListParams::default()
            }),
        )
        .await?;
        assert_eq!(next_page.environments.len(), 1);
        assert_ne!(
            next_page.environments[0].environment_id,
            first_page.environments[0].environment_id
        );
        // The last page carries no cursor.
        assert_eq!(next_page.next_after, None);
        let listed_b = calling(
            caller_b.clone(),
            api_b.list_environments(EnvironmentListParams::default()),
        )
        .await?;
        assert_eq!(listed_b.environments.len(), 1);

        // Power is a synchronous pass-through: the answer is recorded.
        let paused = calling(
            caller_a.clone(),
            api_a.put_environment_power(EnvironmentPowerPutParams {
                environment_id: environment_id.clone(),
                power: EnvironmentPowerStateView::Paused,
            }),
        )
        .await?
        .environment;
        assert_eq!(paused.state, EnvironmentStateView::Open);
        assert_eq!(paused.status, EnvironmentStatusView::Paused);
        // The data route dial is the wake signal: a paused target refuses
        // `waking` while it resumes, then upgrades.
        let route = provider_data_route(
            &DataRouteBase::new(effective.clone())?,
            &TargetOwner {
                universe_id: UniverseId::new(universe_a.to_string())?,
                environment_id: ProtocolEnvironmentId::new(environment_id.clone())?,
            },
            &ProviderTargetId::new(target.clone())?,
        );
        let options = || {
            environment_client::ConnectOptions::new(
                temporal_runtime::environments::gateway::runtime_client_info(),
            )
            .with_bearer_token(guarded.credential().expect("guarded credential"))
        };
        assert_eq!(
            expect_refusal(&route, options())
                .await
                .map_err(anyhow::Error::msg)?,
            DataRouteRefusal::Waking {}
        );
        let (client, _) = environment_client::DataClient::connect_initialized(&route, options())
            .await
            .expect("the woken target upgrades");
        let _ = client.close().await;

        // Ingress is a synchronous pass-through too; the endpoint is cached.
        let ingress = calling(
            caller_a.clone(),
            api_a.put_environment_ingress(EnvironmentIngressPutParams {
                environment_id: environment_id.clone(),
                access: None,
                enabled: true,
            }),
        )
        .await?
        .environment;
        assert_eq!(
            public_endpoint(&ingress).as_deref(),
            Some(FAKE_INGRESS_ENDPOINT)
        );
        assert!(matches!(
            ingress.source,
            EnvironmentSourceView::Provisioned {
                ingress_access: Some(api::EnvironmentIngressAccess::Universe),
                ..
            }
        ));
        let public = calling(
            caller_a.clone(),
            api_a.put_environment_ingress(EnvironmentIngressPutParams {
                environment_id: environment_id.clone(),
                enabled: true,
                access: Some(api::EnvironmentIngressAccess::Public),
            }),
        )
        .await?
        .environment;
        assert!(matches!(
            public.source,
            EnvironmentSourceView::Provisioned {
                ingress_access: Some(api::EnvironmentIngressAccess::Public),
                ..
            }
        ));
        let removed = calling(
            caller_a.clone(),
            api_a.put_environment_ingress(EnvironmentIngressPutParams {
                environment_id: environment_id.clone(),
                access: None,
                enabled: false,
            }),
        )
        .await?
        .environment;
        assert_eq!(public_endpoint(&removed), None);
        assert!(matches!(
            removed.source,
            EnvironmentSourceView::Provisioned {
                ingress_access: None,
                ..
            }
        ));

        // Disabling direct attachment forbids new registrations. Previously
        // stored external environments can still be closed.
        let external_create = calling(
            caller_a.clone(),
            api_a.create_external_environment(api::EnvironmentExternalCreateParams {
                environment_id: None,
                request_id: format!("external-{suffix}"),
                endpoint: format!("ws://127.0.0.1:1/{suffix}"),
                display_name: None,
                metadata: BTreeMap::new(),
            }),
        )
        .await
        .expect_err("direct attachment is disabled");
        assert_eq!(external_create.kind, api::AgentApiErrorKind::Forbidden);
        let external = state_a
            .store
            .create_external_environment(environments::CreateExternalEnvironment {
                request_id: environments::EnvironmentProvisionRequestId::new(format!(
                    "external-{suffix}"
                )),
                environment_id: environments::EnvironmentId::new(format!("ext-{suffix}")),
                endpoint: "ws://127.0.0.1:1/".parse()?,
                display_name: None,
                metadata: BTreeMap::new(),
                created_at_ms: 1,
            })
            .await?;
        let external_power = calling(
            caller_a.clone(),
            api_a.put_environment_power(EnvironmentPowerPutParams {
                environment_id: external.environment_id.to_string(),
                power: EnvironmentPowerStateView::Paused,
            }),
        )
        .await
        .expect_err("external environments have no power control");
        assert_eq!(external_power.kind, api::AgentApiErrorKind::Rejected);
        let closed_external = calling(
            caller_a.clone(),
            api_a.close_environment(EnvironmentCloseParams {
                environment_id: external.environment_id.to_string(),
            }),
        )
        .await?
        .environment;
        assert_eq!(closed_external.state, EnvironmentStateView::Closed);

        // A target the provider removed on its own ends its environment at
        // the next display sweep.
        assert!(guarded.end_target(&second.environment_id).await);
        calling(caller_a.clone(), api_a.reconcile_environments_once()).await?;
        let ended = calling(
            caller_a.clone(),
            wait_for(api_a, &second.environment_id, "end", |environment| {
                environment.state == EnvironmentStateView::Closed
            }),
        )
        .await?;
        assert_eq!(
            ended.close_reason,
            Some(EnvironmentCloseReasonView::ProviderEnded)
        );

        // Unbinding cuts off tenant controller calls even on an open target.
        assert!(replace(vec![]).await?.bindings.is_empty());
        let inventory = calling(
            caller_a.clone(),
            api_a.read_environment(api::EnvironmentReadParams {
                environment_id: environment_id.clone(),
            }),
        )
        .await?;
        assert_eq!(inventory.environment.state, EnvironmentStateView::Open);
        let templates = calling(
            caller_a.clone(),
            api_a.list_environment_templates(EnvironmentTemplateListParams { provider_id: None }),
        )
        .await?;
        assert!(templates.templates.is_empty());
        let power = calling(
            caller_a.clone(),
            api_a.put_environment_power(EnvironmentPowerPutParams {
                environment_id: environment_id.clone(),
                power: EnvironmentPowerStateView::Paused,
            }),
        )
        .await
        .expect_err("the universe lost access to the target's provider");
        assert_eq!(power.kind, api::AgentApiErrorKind::NotFound);
        let ingress = calling(
            caller_a.clone(),
            api_a.put_environment_ingress(EnvironmentIngressPutParams {
                environment_id: environment_id.clone(),
                access: Some(api::EnvironmentIngressAccess::Public),
                enabled: true,
            }),
        )
        .await
        .expect_err("the universe cannot enable public ingress after unbinding");
        assert_eq!(ingress.kind, api::AgentApiErrorKind::NotFound);

        // Close until gone, including the target whose binding was removed.
        for (api, caller, environment_id) in [
            (api_a, &caller_a, environment_id.as_str()),
            (api_b, &caller_b, open_created.environment_id.as_str()),
        ] {
            calling(caller.clone(), async {
                api.close_environment(EnvironmentCloseParams {
                    environment_id: environment_id.to_owned(),
                })
                .await?;
                let closed = wait_for(api, environment_id, "close", |environment| {
                    environment.state == EnvironmentStateView::Closed
                })
                .await?;
                assert_eq!(
                    closed.close_reason,
                    Some(EnvironmentCloseReasonView::Requested)
                );
                anyhow::Ok(())
            })
            .await?;
        }
        assert_eq!(guarded.target_count().await, 0);
        assert_eq!(open.target_count().await, 0);
        let closed_power = calling(
            caller_a.clone(),
            api_a.put_environment_power(EnvironmentPowerPutParams {
                environment_id: environment_id.clone(),
                power: EnvironmentPowerStateView::Running,
            }),
        )
        .await
        .expect_err("a closed environment has no power control");
        assert_eq!(closed_power.kind, api::AgentApiErrorKind::Rejected);
        anyhow::Ok(())
    }
    .await;

    reconciler.abort();
    let _ = reconciler.await;
    cleanup(&runtime, &operator, &pool, universe_a, &guarded_id).await;
    cleanup(&runtime, &operator, &pool, universe_b, &open_id).await;
    result
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Temporal + Postgres env"]
async fn environment_provider_outage_backs_off_per_row() -> anyhow::Result<()> {
    let _ = dotenvy::dotenv();
    require_live_env()?;
    let (runtime, pool) = live_runtime("environment-provider-outage-live").await?;
    let operator = GatewayDeploymentApi::new(runtime.clone());
    let suffix = Uuid::new_v4().simple().to_string();
    let provider_id = format!("fake-outage-{suffix}");
    let universe_id = Uuid::new_v4();
    let controller = FakeController::start().await?;

    let result = async {
        provider_universe(&operator, universe_id, &provider_id, &controller).await?;
        let state = runtime.state_for(universe_id).await?;
        let caller = universe_caller(universe_id);
        let api = state.api.as_ref();
        controller.set_reachable(false);
        let created = calling(
            caller.clone(),
            api.create_environment(create_params(&format!("outage-{suffix}"), &provider_id)),
        )
        .await?
        .environment;
        let environment_id = environments::EnvironmentId::new(created.environment_id.clone());
        // Each pass that cannot reach the provider counts one attempt and
        // pushes the row's next attempt out; the row stays provisioning.
        for expected in 1..=2_u32 {
            calling(caller.clone(), api.reconcile_environments_once()).await?;
            let record = state.store.read_environment(&environment_id).await?;
            assert_eq!(record.state, environments::EnvironmentState::Provisioning);
            let source = record.provisioned().expect("provisioned");
            assert_eq!(source.attempts, expected);
            assert!(
                source.next_attempt_at_ms.expect("scheduled") > record.updated_at_ms,
                "the next attempt is backed off"
            );
            assert!(
                record
                    .state_message
                    .as_deref()
                    .is_some_and(|message| message.contains("unreachable")),
                "{:?}",
                record.state_message
            );
        }
        controller.set_reachable(true);
        calling(
            caller.clone(),
            wait_for_environment_state(api, &created.environment_id, EnvironmentStateView::Open),
        )
        .await?;
        let opened = state.store.read_environment(&environment_id).await?;
        assert_eq!(opened.state_message, None);
        assert_eq!(opened.provisioned().expect("provisioned").attempts, 0);

        // A close while the provider is down waits for it; nothing is
        // abandoned.
        controller.set_reachable(false);
        calling(
            caller.clone(),
            api.close_environment(EnvironmentCloseParams {
                environment_id: created.environment_id.clone(),
            }),
        )
        .await?;
        calling(caller.clone(), api.reconcile_environments_once()).await?;
        let closing = state.store.read_environment(&environment_id).await?;
        assert_eq!(closing.state, environments::EnvironmentState::Closing);
        assert_eq!(closing.provisioned().expect("provisioned").attempts, 1);
        controller.set_reachable(true);
        calling(
            caller.clone(),
            wait_for_environment_state(api, &created.environment_id, EnvironmentStateView::Closed),
        )
        .await?;
        assert_eq!(controller.target_count().await, 0);
        anyhow::Ok(())
    }
    .await;

    cleanup(&runtime, &operator, &pool, universe_id, &provider_id).await;
    result
}

/// The network of an environment once nothing about it is pending.
async fn settled_network(
    api: &GatewayAgentApi,
    environment_id: &str,
) -> anyhow::Result<api::EnvironmentNetworkView> {
    let started = std::time::Instant::now();
    loop {
        let network = api
            .read_environment_network(api::EnvironmentNetworkReadParams {
                environment_id: environment_id.to_owned(),
            })
            .await?
            .network;
        if !matches!(
            network.enforcement,
            Some(api::EnvironmentNetworkEnforcementView::Pending { .. })
        ) {
            return Ok(network);
        }
        if started.elapsed() > Duration::from_secs(15) {
            anyhow::bail!("the network of {environment_id} did not settle: {network:?}");
        }
        api.reconcile_environments_once().await?;
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Temporal + Postgres env"]
async fn a_machine_starts_with_its_variables_and_network_and_keeps_their_changes()
-> anyhow::Result<()> {
    let _ = dotenvy::dotenv();
    require_live_env()?;
    let (runtime, pool) = live_runtime("environment-settings-live").await?;
    let operator = GatewayDeploymentApi::new(runtime.clone());
    let suffix = Uuid::new_v4().simple().to_string();
    let provider_id = format!("fake-settings-{suffix}");
    let universe_id = Uuid::new_v4();
    let controller = FakeController::start().await?;

    let plain = |value: &str| api::EnvironmentVariableInput {
        source: api::EnvironmentVariableSourceView::Value {
            value: value.to_owned(),
        },
        delivery: Default::default(),
        description: None,
        metadata: BTreeMap::new(),
    };
    let destination = |host: &str| api::EnvironmentDestinationInput {
        host: host.to_owned(),
        ports: vec![1521],
        description: Some("the ledger".to_owned()),
        metadata: BTreeMap::new(),
    };
    let result = async {
        provider_universe(&operator, universe_id, &provider_id, &controller).await?;
        let state = runtime.state_for(universe_id).await?;
        let api = state.api.as_ref();
        calling(universe_caller(universe_id), async {
            let request = EnvironmentCreateParams {
                variables: [("AWS_REGION".to_owned(), plain("eu-west-1"))].into(),
                network: Some(api::EnvironmentNetworkInput {
                    access: api::EnvironmentNetworkAccessView::Restricted,
                    destinations: [("ledger".to_owned(), destination("10.1.2.3"))].into(),
                }),
                ..create_params(&format!("settings-{suffix}"), &provider_id)
            };
            let environment_id = api
                .create_environment(request.clone())
                .await?
                .environment
                .environment_id;
            // The background reconciler does not run here.
            wait_for_environment_state(api, &environment_id, EnvironmentStateView::Open).await?;
            let sent = controller
                .sent_network(&environment_id)
                .await
                .expect("sent");
            assert_eq!(sent.revision, 1);
            assert_eq!(sent.destinations.len(), 1);
            let network = settled_network(api, &environment_id).await?;
            assert_eq!(
                network.enforcement,
                Some(api::EnvironmentNetworkEnforcementView::Enforced {})
            );
            assert_eq!(
                network.destinations[0].state,
                Some(api::EnvironmentDestinationStateView::Active)
            );

            // Changes, all or none, and none lost to a retry of the create.
            let put = |variables: Vec<(&str, &str)>, create_only| {
                api.put_environment_variables(api::EnvironmentVariablePutParams {
                    environment_id: environment_id.clone(),
                    variables: variables
                        .into_iter()
                        .map(|(name, value)| (name.to_owned(), plain(value)))
                        .collect(),
                    create_only,
                })
            };
            put(
                vec![("AWS_REGION", "us-east-1"), ("TNS_ADMIN", "/etc/tns")],
                false,
            )
            .await?;
            let conflict = put(vec![("NEW", "1"), ("TNS_ADMIN", "/x")], true)
                .await
                .expect_err("the name exists");
            assert_eq!(conflict.kind, api::AgentApiErrorKind::Conflict);
            let conflict = put(vec![("aws_region", "x")], false)
                .await
                .expect_err("the names differ only in case");
            assert_eq!(conflict.kind, api::AgentApiErrorKind::InvalidRequest);
            api.create_environment(request).await?;
            api.delete_environment_variable(api::EnvironmentVariableDeleteParams {
                environment_id: environment_id.clone(),
                name: "TNS_ADMIN".to_owned(),
            })
            .await?;
            let listed = api
                .list_environment_variables(api::EnvironmentVariableListParams {
                    environment_id: environment_id.clone(),
                })
                .await?
                .variables;
            assert_eq!(listed.len(), 1);
            assert_eq!(listed[0].source, plain("us-east-1").source);

            let update = |access, destinations: &[(&str, &str)], remove: &[&str]| {
                api.update_environment_network(api::EnvironmentNetworkUpdateParams {
                    environment_id: environment_id.clone(),
                    access,
                    destinations: destinations
                        .iter()
                        .map(|(name, host)| ((*name).to_owned(), destination(host)))
                        .collect(),
                    remove_destinations: remove.iter().map(|name| (*name).to_owned()).collect(),
                    create_only: false,
                })
            };
            let missing = update(None, &[("late", "10.1.2.9")], &["elsewhere"])
                .await
                .expect_err("one name does not exist");
            assert_eq!(missing.kind, api::AgentApiErrorKind::NotFound);
            // One request is one change.
            let changed = update(None, &[("wiki", "wiki.example.com")], &["ledger"])
                .await?
                .network;
            assert_eq!(changed.revision, 2);
            let network = settled_network(api, &environment_id).await?;
            assert_eq!(network.revision, 2);
            assert_eq!(network.destinations.len(), 1);
            // This provider only knows addresses.
            assert_eq!(
                network.destinations[0].state,
                Some(api::EnvironmentDestinationStateView::Blocked)
            );
            assert!(network.destinations[0].message.is_some());
            assert_eq!(
                controller
                    .sent_network(&environment_id)
                    .await
                    .expect("sent")
                    .revision,
                2
            );
            let opened = update(Some(api::EnvironmentNetworkAccessView::Open), &[], &[])
                .await?
                .network;
            assert_eq!(opened.enforcement, None);

            api.close_environment(EnvironmentCloseParams {
                environment_id: environment_id.clone(),
            })
            .await?;
            wait_for_environment_state(api, &environment_id, EnvironmentStateView::Closed).await?;
            let closed = put(vec![("LATE", "1")], false)
                .await
                .expect_err("a closed environment is not changed");
            assert_eq!(closed.kind, api::AgentApiErrorKind::InvalidRequest);
            anyhow::Ok(())
        })
        .await
    }
    .await;

    cleanup(&runtime, &operator, &pool, universe_id, &provider_id).await;
    result
}

fn require_live_env() -> anyhow::Result<()> {
    if std::env::var("LIGHTSPEED_TEST_POSTGRES_URL").is_err()
        && std::env::var("LIGHTSPEED_POSTGRES_URL").is_err()
    {
        anyhow::bail!(
            "LIGHTSPEED_TEST_POSTGRES_URL or LIGHTSPEED_POSTGRES_URL must be set; run ./dev.sh infra and source scripts/dev/env.sh"
        );
    }
    Ok(())
}
