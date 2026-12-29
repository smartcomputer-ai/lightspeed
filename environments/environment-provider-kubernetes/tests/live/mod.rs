//! What the tests against an installed operator share.
use std::time::Duration;

use environment_client::{ConnectOptions, DataClient};
use environment_protocol::{
    control::target::TargetOwner,
    handshake::ImplementationInfo,
    ids::{EnvironmentId, UniverseId},
};
use tokio::time::sleep;

pub fn owner() -> TargetOwner {
    TargetOwner {
        universe_id: UniverseId::new("lightspeed-conformance").expect("valid universe"),
        environment_id: EnvironmentId::new(uuid::Uuid::new_v4().to_string())
            .expect("valid environment"),
    }
}

pub async fn connection() -> anyhow::Result<(String, ConnectOptions)> {
    let endpoint = std::env::var("LIGHTSPEED_KUBERNETES_CONTROLLER_URL")?;
    let credential =
        tokio::fs::read_to_string(std::env::var("LIGHTSPEED_KUBERNETES_CREDENTIAL_FILE")?).await?;
    let options = ConnectOptions::new(ImplementationInfo::new("kubernetes-provider-live")?)
        .with_bearer_token(credential.trim_end().to_owned());
    Ok((endpoint, options))
}

pub async fn dial(route: &str, options: &ConnectOptions) -> anyhow::Result<DataClient> {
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
