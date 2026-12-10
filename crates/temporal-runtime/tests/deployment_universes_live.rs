//! Live acceptance for addressing universes through the deployment API: a
//! universe is named when it is created, reached by UUID or handle, renamed
//! only explicitly, and purged under either name.

use std::sync::Arc;

use api::{
    AgentApiErrorKind, DeploymentApiService, DeploymentUniverseCreateParams,
    DeploymentUniverseDeleteParams, DeploymentUniverseHandlePutParams,
    DeploymentUniverseReadParams, DeploymentUniverseVaultsPutParams, DeploymentVaultCreateParams,
    DeploymentVaultDeleteParams,
};
use temporal_runtime::{
    DeploymentStores, UniverseRuntime,
    gateway::{
        GatewayDeploymentApi,
        request_context::{RequestContext, with_request_context as calling},
    },
};
use temporal_workflow::{TemporalConnectionConfig, connect_temporal};
use uuid::Uuid;

fn deployment_caller() -> RequestContext {
    RequestContext::local(api::AccessScope::Deployment)
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Temporal + Postgres env"]
async fn universes_are_addressed_by_uuid_or_handle() -> anyhow::Result<()> {
    let _ = dotenvy::dotenv();
    if std::env::var("LIGHTSPEED_TEST_POSTGRES_URL").is_err()
        && std::env::var("LIGHTSPEED_POSTGRES_URL").is_err()
    {
        anyhow::bail!(
            "LIGHTSPEED_TEST_POSTGRES_URL or LIGHTSPEED_POSTGRES_URL must be set; run ./dev.sh infra and source scripts/dev/env.sh"
        );
    }
    let stores = DeploymentStores::from_env().await?;
    let pool = stores.pool().clone();
    let runtime = Arc::new(UniverseRuntime::new(
        connect_temporal(&TemporalConnectionConfig::from_env()?).await?,
        format!("deployment-universes-live-{}", Uuid::new_v4().simple()),
        Some("http://127.0.0.1:18080".to_owned()),
        stores,
    )?);
    let operator = GatewayDeploymentApi::new(runtime.clone());

    let named = Uuid::new_v4();
    let derived = Uuid::new_v4();
    let suffix = &Uuid::new_v4().simple().to_string()[..12];
    let handle = format!("live-{suffix}");
    let renamed = format!("live-renamed-{suffix}");

    let result = async {
        let create = |universe_id: Uuid, handle: Option<&str>| {
            calling(
                deployment_caller(),
                operator.create_universe(DeploymentUniverseCreateParams {
                    vaults: Vec::new(),
                    universe_id: universe_id.to_string(),
                    handle: handle.map(str::to_owned),
                    metadata: Default::default(),
                    protected: false,
                    expires_at_ms: None,
                }),
            )
        };
        let read = |universe: &str| {
            calling(
                deployment_caller(),
                operator.read_universe(DeploymentUniverseReadParams {
                    universe: universe.to_owned(),
                }),
            )
        };
        let rename = |universe: &str, handle: &str| {
            calling(
                deployment_caller(),
                operator.put_universe_handle(DeploymentUniverseHandlePutParams {
                    universe: universe.to_owned(),
                    handle: handle.to_owned(),
                }),
            )
        };

        // Named at creation, or by derivation from the UUID.
        let created = create(named, Some(&handle)).await?;
        assert!(created.created);
        assert_eq!(created.universe.handle, handle);
        let created = create(derived, None).await?;
        assert_eq!(
            created.universe.handle,
            store_pg::default_universe_handle(derived)
        );

        // Creating again reports the existing universe and never renames it.
        let again = create(named, Some("some-other-name")).await?;
        assert!(!again.created);
        assert_eq!(again.universe.handle, handle);

        // A name is refused when it is malformed or already taken.
        for refused in ["Research", "my.universe", &Uuid::new_v4().to_string()] {
            let error = create(Uuid::new_v4(), Some(refused)).await.unwrap_err();
            assert_eq!(error.kind, AgentApiErrorKind::InvalidRequest, "{refused}");
        }
        let error = create(Uuid::new_v4(), Some(&handle)).await.unwrap_err();
        assert_eq!(error.kind, AgentApiErrorKind::Conflict);

        // Either form reaches the same universe.
        for reference in [named.to_string(), handle.clone()] {
            let universe = read(&reference).await?.universe;
            assert_eq!(universe.universe_id, named.to_string());
            assert_eq!(universe.handle, handle);
        }
        for unknown in [Uuid::new_v4().to_string(), "nobody-here".to_owned()] {
            let error = read(&unknown).await.unwrap_err();
            assert_eq!(error.kind, AgentApiErrorKind::NotFound, "{unknown}");
        }

        // A rename addressed by the current handle releases it at once.
        let universe = rename(&handle, &renamed).await?.universe;
        assert_eq!(universe.universe_id, named.to_string());
        assert_eq!(universe.handle, renamed);
        assert_eq!(
            read(&handle).await.unwrap_err().kind,
            AgentApiErrorKind::NotFound
        );
        assert_eq!(
            read(&renamed).await?.universe.universe_id,
            named.to_string()
        );
        let error = rename(&derived.to_string(), &renamed).await.unwrap_err();
        assert_eq!(error.kind, AgentApiErrorKind::Conflict);
        let error = rename(&derived.to_string(), "Not A Handle")
            .await
            .unwrap_err();
        assert_eq!(error.kind, AgentApiErrorKind::InvalidRequest);

        // A purge addressed by handle removes that universe and frees its name.
        let purged = calling(
            deployment_caller(),
            operator.delete_universe(DeploymentUniverseDeleteParams {
                universe: renamed.clone(),
            }),
        )
        .await?;
        assert_eq!(purged.universe_id, named.to_string());
        assert_eq!(purged.state, api::UniverseDeletionState::Deleting);
        assert!(read(&named.to_string()).await?.universe.deletion.is_some());
        assert_eq!(
            create(named, None).await.unwrap_err().kind,
            AgentApiErrorKind::Conflict
        );
        assert_eq!(
            read(&renamed).await.unwrap_err().kind,
            AgentApiErrorKind::NotFound
        );
        let universe = rename(&derived.to_string(), &renamed).await?.universe;
        assert_eq!(universe.universe_id, derived.to_string());
        anyhow::Ok(())
    }
    .await;

    for universe_id in [named, derived] {
        let _ = store_pg::delete_universe(&pool, universe_id).await;
    }
    result
}

/// A universe's own vault is never deleted through the vault methods, and a
/// repeated universe create ignores its `vaults`, even one that no longer
/// exists.
#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ./dev.sh infra or compatible Temporal + Postgres env"]
async fn vault_methods_leave_own_vaults_alone_and_repeated_creates_ignore_vaults()
-> anyhow::Result<()> {
    let _ = dotenvy::dotenv();
    if std::env::var("LIGHTSPEED_TEST_POSTGRES_URL").is_err()
        && std::env::var("LIGHTSPEED_POSTGRES_URL").is_err()
    {
        anyhow::bail!(
            "LIGHTSPEED_TEST_POSTGRES_URL or LIGHTSPEED_POSTGRES_URL must be set; run ./dev.sh infra and source scripts/dev/env.sh"
        );
    }
    let stores = DeploymentStores::from_env().await?;
    let pool = stores.pool().clone();
    let runtime = Arc::new(UniverseRuntime::new(
        connect_temporal(&TemporalConnectionConfig::from_env()?).await?,
        format!("deployment-vaults-live-{}", Uuid::new_v4().simple()),
        Some("http://127.0.0.1:18080".to_owned()),
        stores,
    )?);
    let operator = GatewayDeploymentApi::new(runtime.clone());

    let universe_id = Uuid::new_v4();
    let suffix = &Uuid::new_v4().simple().to_string()[..12];
    let vault_handle = format!("live-vault-{suffix}");

    let result = async {
        let create = |vaults: Vec<String>| {
            calling(
                deployment_caller(),
                operator.create_universe(DeploymentUniverseCreateParams {
                    vaults,
                    universe_id: universe_id.to_string(),
                    handle: Some(format!("live-{suffix}")),
                    metadata: Default::default(),
                    protected: false,
                    expires_at_ms: None,
                }),
            )
        };
        let delete_vault = |vault: String| {
            calling(
                deployment_caller(),
                operator.delete_vault(DeploymentVaultDeleteParams { vault }),
            )
        };

        let vault = calling(
            deployment_caller(),
            operator.create_vault(DeploymentVaultCreateParams {
                vault_id: None,
                handle: vault_handle.clone(),
                display_name: None,
                metadata: Default::default(),
            }),
        )
        .await?
        .vault;
        let created = create(vec![vault_handle.clone()]).await?;
        assert!(created.created);

        // The universe's own vault has the universe's id and is not a shared
        // vault: deleting it by that id names nothing.
        let error = delete_vault(universe_id.to_string()).await.unwrap_err();
        assert_eq!(error.kind, AgentApiErrorKind::NotFound);

        // An attached shared vault cannot be deleted; once detached it can.
        let error = delete_vault(vault_handle.clone()).await.unwrap_err();
        assert_eq!(error.kind, AgentApiErrorKind::Conflict);
        calling(
            deployment_caller(),
            operator.put_universe_vaults(DeploymentUniverseVaultsPutParams {
                universe: universe_id.to_string(),
                vaults: Vec::new(),
            }),
        )
        .await?;
        let deleted = delete_vault(vault_handle.clone()).await?;
        assert!(deleted.deleted);
        assert_eq!(deleted.vault_id, vault.vault_id);

        // Deleting by an unknown id is idempotent; an unknown handle is not
        // found.
        assert!(!delete_vault(Uuid::new_v4().to_string()).await?.deleted);
        let error = delete_vault(format!("nobody-{suffix}")).await.unwrap_err();
        assert_eq!(error.kind, AgentApiErrorKind::NotFound);

        // Creating the existing universe again ignores its vaults, so a
        // vault that has gone since does not make the call fail.
        let again = create(vec![vault_handle.clone()]).await?;
        assert!(!again.created);

        // A new universe naming a vault that does not exist is refused.
        let error = calling(
            deployment_caller(),
            operator.create_universe(DeploymentUniverseCreateParams {
                vaults: vec![vault_handle.clone()],
                universe_id: Uuid::new_v4().to_string(),
                handle: None,
                metadata: Default::default(),
                protected: false,
                expires_at_ms: None,
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(error.kind, AgentApiErrorKind::NotFound);
        anyhow::Ok(())
    }
    .await;

    let _ = store_pg::delete_universe(&pool, universe_id).await;
    if let Ok(vault_id) = store_pg::resolve_shared_vault(&pool, &vault_handle).await {
        let _ = store_pg::delete_vault(&pool, vault_id).await;
    }
    result
}
