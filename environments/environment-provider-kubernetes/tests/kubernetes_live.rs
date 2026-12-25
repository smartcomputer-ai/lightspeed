//! Black-box check against an installed operator. Creates and destroys a real Pod.
use anyhow::{Context, ensure};
use k8s_openapi::api::{
    apps::v1::StatefulSet,
    core::v1::{PersistentVolumeClaim, Pod, Service},
};
use kube::{
    Api, ResourceExt,
    api::{DeleteParams, Preconditions},
};
use std::{sync::Arc, time::Duration};
use tokio::time::{sleep, timeout};

use environment_client::{
    ConnectOptions, ControllerClient, DataClient,
    conformance::controller::{ControllerConformance, run},
};
use environment_protocol::{
    bytes::ByteChunk,
    control::target::{CloseTargetParams, CreateTargetParams, TargetOwner, TargetPhase, TargetRef},
    data::fs::{ReadFileParams, WriteCondition, WriteFileParams},
    handshake::ImplementationInfo,
    ids::{EnvironmentId, TemplateId, UniverseId},
    paths::EnvironmentPath,
    routes::{DataRouteBase, provider_data_route},
};

fn owner() -> TargetOwner {
    TargetOwner {
        universe_id: UniverseId::new("lightspeed-conformance").expect("valid universe"),
        environment_id: EnvironmentId::new(uuid::Uuid::new_v4().to_string())
            .expect("valid environment"),
    }
}
async fn connection() -> anyhow::Result<(String, ConnectOptions)> {
    let endpoint = std::env::var("LIGHTSPEED_KUBERNETES_CONTROLLER_URL")?;
    let credential =
        tokio::fs::read_to_string(std::env::var("LIGHTSPEED_KUBERNETES_CREDENTIAL_FILE")?).await?;
    let options = ConnectOptions::new(ImplementationInfo::new("kubernetes-provider-live")?)
        .with_bearer_token(credential.trim_end().to_owned());
    Ok((endpoint, options))
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires a test Kubernetes provider, credential file, and disposable template"]
async fn operator_controller_and_data_routes_conform() -> anyhow::Result<()> {
    let (endpoint, options) = connection().await?;
    let template = TemplateId::new(std::env::var("LIGHTSPEED_KUBERNETES_TEMPLATE_ID")?)?;
    let routes = DataRouteBase::derived_from_controller(&endpoint)?;
    let mut suite = ControllerConformance::new(endpoint, options, template, Arc::new(owner));
    suite.data_route_base = Some(routes);
    run(&suite).await.into_result()?;
    Ok(())
}

async fn dial(route: &str, options: &ConnectOptions) -> anyhow::Result<DataClient> {
    loop {
        match DataClient::connect_initialized(route, options.clone()).await {
            Ok((client, _)) => return Ok(client),
            Err(e) if e.data_route_refusal().is_some_and(|r| r.is_retryable()) => {
                sleep(Duration::from_millis(e.retry_after_ms().unwrap_or(2000))).await;
            }
            Err(e) => return Err(e.into()),
        }
    }
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires a disposable persistent template and test-cluster access to replace its Pod"]
async fn workspace_survives_replacement_but_not_close() -> anyhow::Result<()> {
    let (endpoint, options) = connection().await?;
    let namespace = std::env::var("LIGHTSPEED_KUBERNETES_WORKLOAD_NAMESPACE")?;
    let client = kube::Client::try_default().await?;
    let pods: Api<Pod> = Api::namespaced(client.clone(), &namespace);
    let claims: Api<PersistentVolumeClaim> = Api::namespaced(client.clone(), &namespace);
    let sets: Api<StatefulSet> = Api::namespaced(client.clone(), &namespace);
    let services: Api<Service> = Api::namespaced(client, &namespace);
    let (controller, _) = ControllerClient::connect_initialized(&endpoint, options.clone()).await?;
    let request = CreateTargetParams {
        owner: owner(),
        template_id: TemplateId::new(std::env::var(
            "LIGHTSPEED_KUBERNETES_PERSISTENT_TEMPLATE_ID",
        )?)?,
        display_name: None,
        idle: None,
    };
    let exercise = async {
        let id = controller
            .create_target(&request)
            .await?
            .target
            .target_id
            .context("missing target id")?;
        let name = format!("ls-{}", id.as_str());
        let pod_name = format!("{name}-0");
        let route = provider_data_route(
            &DataRouteBase::derived_from_controller(&endpoint)?,
            &request.owner,
            &id,
        );
        let first = dial(&route, &options).await?;
        let path = EnvironmentPath::new("/workspace/persistence-check")?;
        let data = ByteChunk::new(uuid::Uuid::new_v4().as_bytes().to_vec());
        first
            .write_file(&WriteFileParams {
                path: path.clone(),
                data: data.clone(),
                create: WriteCondition::IfAbsent,
                if_match: None,
                executable: false,
            })
            .await?;
        first.close().await?;
        let claim_uid = claims
            .get(&name)
            .await?
            .uid()
            .context("missing claim UID")?;
        let pod = pods.get(&pod_name).await?;
        ensure!(
            pod.labels()
                .get("environments.lightspeed.ai/target-id")
                .map(String::as_str)
                == Some(id.as_str()),
            "unexpected workload"
        );
        let uid = pod.uid().context("missing Pod UID")?;
        pods.delete(
            &pod_name,
            &DeleteParams {
                preconditions: Some(Preconditions {
                    uid: Some(uid.clone()),
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
        .await?;
        while pods
            .get_opt(&pod_name)
            .await?
            .and_then(|p| p.uid())
            .as_ref()
            == Some(&uid)
        {
            sleep(Duration::from_secs(1)).await;
        }
        let second = dial(&route, &options).await?;
        ensure!(
            second.initialize_response().daemon_instance_id
                != first.initialize_response().daemon_instance_id,
            "envd was not replaced"
        );
        let contents = second
            .read_file(&ReadFileParams {
                path,
                offset: 0,
                max_bytes: 64,
            })
            .await?;
        ensure!(contents.data == data, "workspace lost its contents");
        second.close().await?;
        ensure!(
            claims.get(&name).await?.uid() == Some(claim_uid),
            "PVC replaced"
        );
        ensure!(
            controller.create_target(&request).await?.target.target_id == Some(id),
            "target ID changed"
        );
        Ok::<_, anyhow::Error>((name, pod_name))
    };
    let result = timeout(Duration::from_secs(180), exercise).await;
    let close = CloseTargetParams {
        target: TargetRef {
            owner: request.owner.clone(),
            target_id: None,
        },
    };
    timeout(Duration::from_secs(120), async {
        while controller.close_target(&close).await?.target.phase != TargetPhase::Closed {
            sleep(Duration::from_secs(2)).await;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    let (name, pod_name) = result??;
    ensure!(pods.get_opt(&pod_name).await?.is_none());
    ensure!(claims.get_opt(&name).await?.is_none());
    ensure!(sets.get_opt(&name).await?.is_none());
    ensure!(services.get_opt(&name).await?.is_none());
    Ok(())
}
