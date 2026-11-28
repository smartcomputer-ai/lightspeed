//! Environment source connections and directory validation; discovery never wakes a machine.
use crate::{
    environments::gateway::EnvironmentGatewayClientConfig,
    environments::resolver::EnvironmentResolver,
};
use environment_client::{ClientError, DataClient};
use environment_protocol::{
    data::{
        handshake::InitializeResponse,
        scan::{ScanParams, ScanResponse, ScanRootResult},
    },
    paths::EnvironmentPath,
};
use harness::{
    ContextEntryInput, ContextEntryKey, CoreAgentCommand, EnvironmentId, EnvironmentsFeature,
    SessionId,
    storage::{BlobStore, BlobStoreError},
};
use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

/// `clientInfo.name` of discovery connections.
const SOURCE_DISCOVERY_CLIENT: &str = "lightspeed-source-discovery";

/// The working directory discovery resolves sources against: the
/// attachment's configured directory, else the daemon's `defaultCwd`. It is
/// proven to exist by the probe root of each discovery scan, not by a
/// separate call.
pub(crate) fn working_directory(
    configured: Option<&str>,
    default: &EnvironmentPath,
) -> Result<EnvironmentPath, String> {
    let Some(value) = configured else {
        return Ok(default.clone());
    };
    environment_client::paths::absolute(value, default.convention())
        .map_err(|error| error.to_string())
}

pub(crate) struct Discovery<'a> {
    resolver: Option<&'a EnvironmentResolver>,
    gateway: Option<&'a EnvironmentGatewayClientConfig>,
    pub feature: Option<&'a EnvironmentsFeature>,
    pub environment_id: Option<&'a EnvironmentId>,
    connection: Option<SourceConnection>,
    // A failed initial platform handshake applies to every source in this refresh.
    connection_error: Option<ObservationError>,
}

#[derive(Clone, Debug, thiserror::Error)]
pub(crate) enum ObservationError {
    #[error("{0}")]
    Unavailable(String),
    #[error("{0}")]
    Invalid(String),
}

pub(crate) struct SourceConnection {
    pub client: DataClient,
    pub initialized: InitializeResponse,
    pub cwd: EnvironmentPath,
    // Includes the universe so cached observations cannot cross routes.
    pub identity: String,
}

impl SourceConnection {
    /// Run a discovery scan with the working-directory probe appended, check
    /// that probe, and return the response without it. `fs/scan` is an
    /// observation, so discovery never resets the idle clock.
    pub async fn scan(&self, mut query: ScanParams) -> Result<ScanResponse, String> {
        if self.initialized.capabilities.filesystem.is_none() {
            return Err("endpoint does not support filesystem source discovery".into());
        }
        tools::environment::sources::with_working_directory_probe(&mut query, &self.cwd);
        let mut scan = self
            .client
            .scan(&query)
            .await
            .map_err(|error| error.to_string())?;
        match scan.roots.pop() {
            Some(ScanRootResult::Complete { .. } | ScanRootResult::Unchanged { .. }) => Ok(scan),
            Some(ScanRootResult::Missing { .. }) => {
                Err(format!("working directory {} does not exist", self.cwd))
            }
            Some(ScanRootResult::Failed { error, .. }) => {
                Err(format!("working directory {}: {error}", self.cwd))
            }
            None => Err("discovery scan answered without its working directory probe".into()),
        }
    }
}

impl Discovery<'_> {
    pub async fn connection(&mut self) -> Result<&mut SourceConnection, ObservationError> {
        if let Some(error) = &self.connection_error {
            return Err(error.clone());
        }
        if self.connection.is_none() {
            self.connection = Some(
                connect(
                    self.resolver.ok_or_else(|| {
                        ObservationError::Unavailable(
                            "environment discovery resolver unavailable".into(),
                        )
                    })?,
                    self.gateway.ok_or_else(|| {
                        ObservationError::Unavailable("environment gateway unavailable".into())
                    })?,
                    self.feature.ok_or_else(|| {
                        ObservationError::Invalid("environment feature unavailable".into())
                    })?,
                    self.environment_id.ok_or_else(|| {
                        ObservationError::Invalid("no environment selected".into())
                    })?,
                )
                .await?,
            );
        }
        Ok(self
            .connection
            .as_mut()
            .expect("connected source discovery"))
    }

    pub fn discard_connection(&mut self) {
        // Abandoned scans were cancelled by the multiplexed client; a fresh
        // connection keeps a failed attempt from affecting the next source.
        if let Some(connection) = self.connection.take() {
            tokio::spawn(async move {
                let _ = connection.client.close().await;
            });
        }
    }
}

pub(crate) struct Publication {
    pub platform: PlatformObservation,
    pub agent_ids: Result<Vec<String>, ObservationError>,
    pub skill_command: Option<CoreAgentCommand>,
    pub prompt_entries: BTreeMap<ContextEntryKey, ContextEntryInput>,
}

pub(crate) enum PlatformObservation {
    Observed(ContextEntryInput),
    Unavailable { scope: String },
    Clear,
}

impl PlatformObservation {
    pub fn commands(self, current: Option<&ContextEntryInput>) -> Vec<CoreAgentCommand> {
        let key = temporal_workflow::ACTIVE_ENVIRONMENT_CATALOG_KEY;
        let mut commands = Vec::new();
        match self {
            Self::Observed(entry) => {
                // Clear every version from a previous scope, including legacy observations
                // that predate scoped publication. A normal catalog upsert retains them.
                let stale = current.filter(|old| old.origin != entry.origin);
                commands.extend(tools::catalog::clear_catalog_command(stale, key));
                commands.extend(tools::catalog::catalog_publication_command(
                    current, key, entry,
                ));
            }
            Self::Unavailable { scope }
                if current.and_then(|entry| entry.origin.as_deref()) == Some(scope.as_str()) => {}
            _ => commands.extend(tools::catalog::clear_catalog_command(current, key)),
        }
        commands
    }
}

#[tracing::instrument(skip_all, fields(%session_id, environment_id = ?environment_id))]
pub(crate) async fn refresh(
    blobs: &dyn BlobStore,
    resolver: Option<&EnvironmentResolver>,
    gateway: Option<&EnvironmentGatewayClientConfig>,
    session_id: &SessionId,
    feature: Option<&EnvironmentsFeature>,
    environment_id: Option<&EnvironmentId>,
    current_skills: Option<&ContextEntryInput>,
) -> Result<Publication, BlobStoreError> {
    let _total = PhaseTimer::new("total");
    let mut discovery = Discovery {
        resolver,
        gateway,
        feature,
        environment_id,
        connection: None,
        connection_error: None,
    };
    let result = async {
        let scope = temporal_workflow::active_environment_platform_origin(feature, environment_id);
        let (platform, agent_ids) =
            match tokio::time::timeout(Duration::from_secs(4), discovery.connection()).await {
                Ok(Ok(connection)) => {
                    let id = environment_id.expect("connected environment");
                    let entry = tools::environment::platform::catalog_entry(
                        blobs,
                        id.as_str(),
                        &connection.initialized,
                        scope.expect("connected environment has an attached scope"),
                    )
                    .await?;
                    (
                        PlatformObservation::Observed(entry),
                        Ok(agent_ids(&connection.initialized)),
                    )
                }
                failure => {
                    let error = match failure {
                        Ok(Err(error)) => error,
                        Err(_) => ObservationError::Unavailable(
                            "environment platform discovery timed out".into(),
                        ),
                        Ok(Ok(_)) => unreachable!("successful discovery handled above"),
                    };
                    discovery.discard_connection();
                    let observation = match (&error, scope) {
                        (ObservationError::Unavailable(_), Some(scope)) => {
                            PlatformObservation::Unavailable { scope }
                        }
                        _ => PlatformObservation::Clear,
                    };
                    discovery.connection_error = Some(error.clone());
                    (observation, Err(error))
                }
            };
        let skill_command =
            crate::environments::skills::refresh(blobs, &mut discovery, session_id, current_skills)
                .await?;
        let prompt_entries = crate::environments::prompts::refresh(blobs, &mut discovery).await?;
        Ok(Publication {
            platform,
            agent_ids,
            skill_command,
            prompt_entries,
        })
    }
    .await;
    if let Some(connection) = discovery.connection.take() {
        let _close = PhaseTimer::new("close");
        let _ = tokio::time::timeout(Duration::from_secs(1), connection.client.close()).await;
    }
    result
}

fn agent_ids(initialized: &InitializeResponse) -> Vec<String> {
    initialized
        .capabilities
        .agent
        .iter()
        .flat_map(|capability| &capability.agents)
        .filter(|agent| agent.driver.as_str() == super::ACP_DRIVER)
        .map(|agent| agent.agent_id.as_str().to_owned())
        .collect()
}

/// Observe advertised agents without waking an environment. The active attachment
/// has already been observed by source discovery and uses that same handshake.
pub(crate) async fn attached_agent_ids(
    resolver: Option<&EnvironmentResolver>,
    gateway: Option<&EnvironmentGatewayClientConfig>,
    feature: &EnvironmentsFeature,
    active: Option<&EnvironmentId>,
    active_result: Result<Vec<String>, ObservationError>,
) -> BTreeMap<String, Option<Vec<String>>> {
    use futures_util::{StreamExt, stream};
    let mut observations: BTreeMap<_, _> = feature
        .environments
        .iter()
        .filter(|a| a.access.allows_exec())
        .map(|a| (a.environment_id.clone(), None))
        .collect();
    if let Some(id) = active
        && let Some(value) = observations.get_mut(id.as_str())
    {
        *value = observed_agent_ids(active_result);
    }
    let (Some(resolver), Some(gateway)) = (resolver, gateway) else {
        return observations;
    };
    let remaining: Vec<_> = observations
        .keys()
        .filter(|id| active.is_none_or(|a| a.as_str() != id.as_str()))
        .cloned()
        .collect();
    // Give each eligible machine a turn within the run's discovery budget,
    // including those queued behind a group of unresponsive routes.
    const PARALLEL_PROBES: usize = 8;
    let waves = remaining.len().div_ceil(PARALLEL_PROBES).max(1);
    let probe_budget = Duration::from_secs(4).div_f64(waves as f64);
    let checks = stream::iter(remaining)
        .map(|id| async move {
            let result = async {
                let env_id = EnvironmentId::try_new(&id)
                    .map_err(|error| ObservationError::Invalid(error.to_string()))?;
                let connection = connect(resolver, gateway, feature, &env_id).await?;
                let ids = agent_ids(&connection.initialized);
                tokio::spawn(async move {
                    let _ = connection.client.close().await;
                });
                Ok(ids)
            };
            let observed = tokio::time::timeout(probe_budget, result)
                .await
                .ok()
                .and_then(observed_agent_ids);
            (id, observed)
        })
        .buffer_unordered(PARALLEL_PROBES);
    futures_util::pin_mut!(checks);
    while let Some((id, result)) = checks.next().await {
        observations.insert(id, result);
    }
    observations
}

fn observed_agent_ids(result: Result<Vec<String>, ObservationError>) -> Option<Vec<String>> {
    match result {
        Ok(ids) => Some(ids),
        Err(ObservationError::Invalid(_)) => Some(Vec::new()),
        Err(ObservationError::Unavailable(_)) => None,
    }
}

// Drop also records elapsed time when a bounded attempt is cancelled.
pub(crate) struct PhaseTimer {
    phase: &'static str,
    started: Instant,
}
impl PhaseTimer {
    pub fn new(phase: &'static str) -> Self {
        Self {
            phase,
            started: Instant::now(),
        }
    }
}
impl Drop for PhaseTimer {
    fn drop(&mut self) {
        tracing::debug!(
            phase = self.phase,
            elapsed_ms = self.started.elapsed().as_secs_f64() * 1000.0,
            "environment source discovery timing"
        );
    }
}

async fn connect(
    resolver: &EnvironmentResolver,
    gateway: &EnvironmentGatewayClientConfig,
    feature: &EnvironmentsFeature,
    id: &EnvironmentId,
) -> Result<SourceConnection, ObservationError> {
    let Some(attachment) = feature.attachment(id.as_str()) else {
        return Err(ObservationError::Invalid(
            "active environment is not attached to this session".into(),
        ));
    };
    let environment = {
        let _timer = PhaseTimer::new("registry");
        resolver.read(id).await.map_err(|error| match error {
            crate::environments::resolver::EnvironmentResolveError::Store(
                environments::EnvironmentRegistryError::NotFound { .. },
            ) => ObservationError::Invalid(error.to_string()),
            _ => ObservationError::Unavailable(error.to_string()),
        })?
    };
    let (client, initialized) = connect_for_observation(resolver, gateway, &environment).await?;
    let identity =
        serde_json::to_string(&(resolver.universe_id(), environment.environment_id.as_str()))
            .expect("source identity is serializable");
    let cwd = match working_directory(
        attachment.working_directory.as_deref(),
        &initialized.default_cwd,
    ) {
        Ok(cwd) => cwd,
        Err(error) => {
            let _ = client.close().await;
            return Err(ObservationError::Invalid(error));
        }
    };
    Ok(SourceConnection {
        client,
        initialized,
        cwd,
        identity,
    })
}

/// The effective default is a live fact. A status read still succeeds when the
/// machine is asleep or the handshake cannot complete.
pub(crate) async fn observe_default_working_directory(
    resolver: &EnvironmentResolver,
    gateway: &EnvironmentGatewayClientConfig,
    environment: &environments::EnvironmentRecord,
) -> Option<String> {
    let observe = async {
        let (client, initialized) = connect_for_observation(resolver, gateway, environment)
            .await
            .ok()?;
        let _ = client.close().await;
        Some(initialized.default_cwd.to_native())
    };
    tokio::time::timeout(Duration::from_secs(4), observe)
        .await
        .ok()
        .flatten()
}

async fn connect_for_observation(
    resolver: &EnvironmentResolver,
    gateway: &EnvironmentGatewayClientConfig,
    environment: &environments::EnvironmentRecord,
) -> Result<(DataClient, InitializeResponse), ObservationError> {
    // A data route dial wakes a powered-down target, and discovery must
    // never do that. A usable row whose last observation shows it powered
    // down (or otherwise not ready) is skipped. The observation can be
    // stale (providers power targets down on their own clock, and a dial
    // wakes them without a write), so the dial also asks the gateway to
    // check the provider first.
    let now_ms = crate::environments::lifecycle::clock_ms();
    if matches!(
        environment.state,
        environments::EnvironmentState::Closing
            | environments::EnvironmentState::Closed
            | environments::EnvironmentState::Failed
    ) {
        return Err(ObservationError::Invalid(
            "environment is closing, closed, or failed".into(),
        ));
    }
    if environment.use_gate(now_ms) != environments::EnvironmentUse::Use
        || environment.display_status() != environments::EnvironmentDisplayStatus::Ready
    {
        return Err(ObservationError::Unavailable(
            "environment is not accessible; discovery does not wake it".into(),
        ));
    }
    let endpoint = gateway.endpoint_for(resolver.universe_id(), environment);
    let _timer = PhaseTimer::new("connect");
    DataClient::connect_initialized(
        &endpoint,
        gateway.no_wake_connect_options(SOURCE_DISCOVERY_CLIENT),
    )
    .await
    .map_err(|error| match &error {
        ClientError::VersionMismatch { .. }
        | ClientError::WrongPlane { .. }
        | ClientError::UpgradeRejected {
            status: 401 | 403, ..
        } => ObservationError::Invalid(error.to_string()),
        _ if matches!(
            error.data_route_refusal(),
            Some(
                environment_protocol::routes::DataRouteRefusal::Gone {}
                    | environment_protocol::routes::DataRouteRefusal::Failed { .. }
            )
        ) =>
        {
            ObservationError::Invalid(error.to_string())
        }
        _ => ObservationError::Unavailable(error.to_string()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_working_directory_is_configured_or_the_daemon_default() {
        let default = EnvironmentPath::new("/workspace").unwrap();
        assert_eq!(working_directory(None, &default).unwrap(), default);
        assert_eq!(
            working_directory(Some("/srv/app/./src/.."), &default)
                .unwrap()
                .as_str(),
            "/srv/app"
        );
        assert!(working_directory(Some("relative"), &default).is_err());
        assert!(working_directory(Some("/../escape"), &default).is_err());
        let windows = EnvironmentPath::new("C:/work").unwrap();
        assert_eq!(
            working_directory(Some(r"d:\build\src\.."), &windows)
                .unwrap()
                .as_str(),
            "D:/build"
        );
        assert!(working_directory(Some(r"C:relative"), &windows).is_err());
        assert!(working_directory(Some("/srv/app"), &windows).is_err());
    }
}
