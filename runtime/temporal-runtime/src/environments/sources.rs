//! Finds instructions, skills and agents on the machine of a session. It never wakes one.
//!
//! Instructions and skills are searched in this order: the session's directory, the home
//! folder of the daemon's user, and the folder of each connected workspace by the id of the
//! workspace. `.agents` comes before `.lightspeed` in each. If two skills have the same name,
//! the first one counts. Instructions are all used, in the same order.
//!
//! The folder of a workspace that has never been complete is left out, because what is there
//! may be only a part. The model is told so.
use crate::environments::{
    gateway::EnvironmentGatewayClientConfig,
    resolver::EnvironmentResolver,
    workspaces::lookup::{absolute_folder, below},
};
use environment_client::{ClientError, DataClient};
use environment_protocol::{
    data::{
        handshake::InitializeResponse,
        scan::{ScanParams, ScanResponse, ScanRootResult},
    },
    paths::EnvironmentPath,
};
use environments::EnvironmentWorkspaceStore;
use harness::{
    ContextEntryInput, ContextEntryKey, CoreAgentCommand, EnvironmentId, EnvironmentUse,
    SessionEnvironment, SessionId,
    storage::{BlobStore, BlobStoreError},
};
use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

/// `clientInfo.name` of discovery connections.
const SOURCE_DISCOVERY_CLIENT: &str = "lightspeed-source-discovery";

/// Most roots of one scan. The protocol allows 32, and one is for the session's directory.
const MAX_SCAN_ROOTS: usize = 31;

pub(crate) struct Discovery<'a> {
    pub environment_handle: Option<String>,
    resolver: Option<&'a EnvironmentResolver>,
    gateway: Option<&'a EnvironmentGatewayClientConfig>,
    workspaces: Option<&'a dyn EnvironmentWorkspaceStore>,
    pub machine: Option<(&'a SessionEnvironment, &'a EnvironmentUse)>,
    connection: Option<SourceConnection>,
    // A failed initial platform handshake applies to every source in this refresh.
    connection_error: Option<ObservationError>,
    /// Whether the session may start agents that are installed on its machine.
    observe_agents: bool,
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
    pub places: Places,
    // Includes the universe so cached observations cannot cross routes.
    pub identity: String,
}

/// Where a session works, and where its instructions and skills are.
pub(crate) struct Places {
    /// The session's directory.
    pub directory: EnvironmentPath,
    /// Where to look, in order.
    pub folders: Vec<EnvironmentPath>,
    /// Folders of workspaces that have never been complete.
    pub incomplete: Vec<EnvironmentPath>,
}

impl SourceConnection {
    /// Scan the roots of `query`, in several requests if there are too many for one. Each
    /// also looks at the session's directory: without it, nothing is loaded. `fs/scan` only
    /// observes, so it never resets the idle clock.
    pub async fn scan(&self, query: ScanParams) -> Result<ScanResponse, String> {
        if self.initialized.capabilities.filesystem.is_none() {
            return Err("endpoint does not support filesystem source discovery".into());
        }
        let parts = query.roots.chunks(MAX_SCAN_ROOTS).map(|roots| {
            let mut part = ScanParams {
                roots: roots.to_vec(),
                ..query.clone()
            };
            tools::environment::sources::with_working_directory_probe(
                &mut part,
                &self.places.directory,
            );
            self.scan_part(part)
        });
        let parts = futures_util::future::try_join_all(parts).await?;
        Ok(ScanResponse {
            roots: parts.into_iter().flat_map(|part| part.roots).collect(),
        })
    }

    async fn scan_part(&self, query: ScanParams) -> Result<ScanResponse, String> {
        let directory = &self.places.directory;
        let mut scan = self
            .client
            .scan(&query)
            .await
            .map_err(|error| error.to_string())?;
        match scan.roots.pop() {
            Some(ScanRootResult::Complete { .. } | ScanRootResult::Unchanged { .. }) => Ok(scan),
            Some(ScanRootResult::Missing { .. })
                if is_in_one_of(directory, &self.places.incomplete) =>
            {
                Err(format!(
                    "this session's directory {directory} is in the folder of a workspace that \
                     is not complete yet"
                ))
            }
            Some(ScanRootResult::Missing { .. }) => Err(format!(
                "this session's directory {directory} does not exist"
            )),
            Some(ScanRootResult::Failed { error, .. }) => {
                Err(format!("this session's directory {directory}: {error}"))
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
                    self.workspaces,
                    self.machine
                        .ok_or_else(|| {
                            ObservationError::Invalid("this session has no environment".into())
                        })?
                        .0,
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
    pub agent_ids: Result<Vec<String>, ObservationError>,
    pub skill_command: Option<CoreAgentCommand>,
    pub prompt_entries: BTreeMap<ContextEntryKey, ContextEntryInput>,
}

impl<'a> Discovery<'a> {
    pub(crate) fn new(
        resolver: Option<&'a EnvironmentResolver>,
        gateway: Option<&'a EnvironmentGatewayClientConfig>,
        workspaces: Option<&'a dyn EnvironmentWorkspaceStore>,
        machine: Option<(&'a SessionEnvironment, &'a EnvironmentUse)>,
        observe_agents: bool,
    ) -> Self {
        Self {
            environment_handle: None,
            observe_agents,
            resolver,
            gateway,
            workspaces,
            machine,
            connection: None,
            connection_error: None,
        }
    }

    #[tracing::instrument(skip_all, fields(%session_id, environment_id = ?self.machine.map(|(machine, _)| &machine.environment_id)))]
    pub(crate) async fn refresh(
        mut self,
        blobs: &dyn BlobStore,
        session_id: &SessionId,
        current_skills: Option<&ContextEntryInput>,
    ) -> Result<Publication, BlobStoreError> {
        let _total = PhaseTimer::new("total");
        let result = async {
            let observe_agents = self.observe_agents && self.machine.is_some();
            let has_sources = self
                .machine
                .is_some_and(|(_, granted)| granted.skills || granted.instructions);
            // Share one bounded handshake across the discovery sources, including failures.
            let agent_ids = if observe_agents || has_sources {
                let observation = tokio::time::timeout(Duration::from_secs(4), self.connection())
                    .await
                    .unwrap_or_else(|_| {
                        Err(ObservationError::Unavailable(
                            "environment discovery timed out".into(),
                        ))
                    });
                match observation {
                    Ok(connection) if observe_agents => Ok(agent_ids(&connection.initialized)),
                    Ok(_) => Ok(Vec::new()),
                    Err(error) => {
                        self.discard_connection();
                        self.connection_error = Some(error.clone());
                        Err(error)
                    }
                }
            } else {
                Ok(Vec::new())
            };
            let skill_command =
                crate::environments::skills::refresh(blobs, &mut self, session_id, current_skills)
                    .await?;
            let prompt_entries = crate::environments::prompts::refresh(blobs, &mut self).await?;
            Ok(Publication {
                agent_ids,
                skill_command,
                prompt_entries,
            })
        }
        .await;
        if let Some(connection) = self.connection.take() {
            let _close = PhaseTimer::new("close");
            let _ = tokio::time::timeout(Duration::from_secs(1), connection.client.close()).await;
        }
        result
    }
}

fn agent_ids(initialized: &InitializeResponse) -> Vec<String> {
    initialized
        .capabilities
        .server
        .iter()
        .flat_map(|capability| &capability.servers)
        .filter(|server| server.driver.as_str() == super::ACP_DRIVER)
        .map(|server| server.name.as_str().to_owned())
        .collect()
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
    workspaces: Option<&dyn EnvironmentWorkspaceStore>,
    machine: &SessionEnvironment,
) -> Result<SourceConnection, ObservationError> {
    let id = EnvironmentId::try_new(&machine.environment_id)
        .map_err(|error| ObservationError::Invalid(error.to_string()))?;
    let environment = {
        let _timer = PhaseTimer::new("registry");
        resolver.read(&id).await.map_err(|error| match error {
            crate::environments::resolver::EnvironmentResolveError::Store(
                environments::EnvironmentRegistryError::NotFound { .. },
            ) => ObservationError::Invalid(error.to_string()),
            _ => ObservationError::Unavailable(error.to_string()),
        })?
    };
    let connected = async {
        match workspaces {
            Some(workspaces) => workspaces
                .list_connected_workspaces(&id)
                .await
                .map_err(|error| ObservationError::Unavailable(error.to_string())),
            None => Ok(Vec::new()),
        }
    };
    let (connection, connected) = tokio::join!(
        connect_for_observation(resolver, gateway, &environment),
        connected,
    );
    let (client, initialized) = connection?;
    let identity =
        serde_json::to_string(&(resolver.universe_id(), environment.environment_id.as_str()))
            .expect("source identity is serializable");
    let found = connected
        .and_then(|connected| places(&initialized, machine.directory.as_deref(), &connected));
    let places = match found {
        Ok(places) => places,
        Err(error) => {
            let _ = client.close().await;
            return Err(error);
        }
    };
    Ok(SourceConnection {
        client,
        initialized,
        places,
        identity,
    })
}

fn is_in_one_of(path: &EnvironmentPath, folders: &[EnvironmentPath]) -> bool {
    folders.iter().any(|folder| below(path, folder).is_some())
}

fn places(
    initialized: &InitializeResponse,
    directory: Option<&str>,
    connected: &[environments::EnvironmentWorkspaceRecord],
) -> Result<Places, ObservationError> {
    let default = &initialized.default_cwd;
    let directory = match directory {
        Some(directory) => {
            environment_client::paths::resolve(default, directory).map_err(|error| {
                ObservationError::Invalid(format!("this session's directory {directory}: {error}"))
            })?
        }
        None => default.clone(),
    };
    let (complete, incomplete): (Vec<_>, Vec<_>) = connected
        .iter()
        .partition(|record| record.sync.synced.is_some());
    let paths = |records: Vec<&environments::EnvironmentWorkspaceRecord>| {
        let paths = records.into_iter();
        paths
            .filter_map(|record| absolute_folder(record, Some(default)))
            .collect::<Vec<_>>()
    };
    let incomplete = paths(incomplete);
    let mut folders = vec![directory.clone()];
    folders.extend(initialized.home_directory.clone());
    folders.extend(paths(complete));
    let mut seen = std::collections::BTreeSet::new();
    folders.retain(|folder| !is_in_one_of(folder, &incomplete) && seen.insert(folder.clone()));
    Ok(Places {
        directory,
        folders,
        incomplete,
    })
}

/// Read daemon facts without waking the machine. The registry still supplies
/// status when there is no live connection.
pub(crate) async fn observe_environment(
    resolver: &EnvironmentResolver,
    gateway: &EnvironmentGatewayClientConfig,
    environment: &environments::EnvironmentRecord,
) -> Option<InitializeResponse> {
    let observe = async {
        let (client, initialized) = connect_for_observation(resolver, gateway, environment)
            .await
            .ok()?;
        let _ = client.close().await;
        Some(initialized)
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

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn machine(default: &str, home: Option<&str>) -> InitializeResponse {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../environments/environment-protocol/fixtures/data/initialize.json"
        ))
        .unwrap();
        let mut response: InitializeResponse =
            serde_json::from_value(fixture["response"].clone()).unwrap();
        response.default_cwd = EnvironmentPath::new(default).unwrap();
        response.home_directory = home.map(|home| EnvironmentPath::new(home).unwrap());
        response
    }

    #[test]
    fn a_directory_is_below_the_default_one_or_absolute() {
        let directory = |default, directory| {
            places(&machine(default, None), directory, &[])
                .map(|places| places.directory.as_str().to_owned())
        };
        assert_eq!(directory("/workspace", None).unwrap(), "/workspace");
        for (given, expected) in [
            ("shop", "/workspace/shop"),
            ("trees/../shop/", "/workspace/shop"),
            ("/srv/app/./src/..", "/srv/app"),
        ] {
            assert_eq!(directory("/workspace", Some(given)).unwrap(), expected);
        }
        assert!(directory("/workspace", Some("/../escape")).is_err());
        for (given, expected) in [(r"d:\build\src\..", "D:/build"), ("shop", "C:/work/shop")] {
            assert_eq!(directory("C:/work", Some(given)).unwrap(), expected);
        }
        for given in [r"C:relative", "/srv/app"] {
            assert!(directory("C:/work", Some(given)).is_err(), "{given}");
        }
    }

    #[test]
    fn a_folder_is_searched_once() {
        let folders = |directory| {
            let places = places(&machine("/work", Some("/work")), directory, &[]).unwrap();
            texts(&places.folders)
        };
        assert_eq!(folders(None), ["/work"]);
        assert_eq!(folders(Some("shop")), ["/work/shop", "/work"]);
    }

    fn texts(paths: &[EnvironmentPath]) -> Vec<String> {
        let paths = paths.iter();
        paths.map(|path| path.as_str().to_owned()).collect()
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_folder_that_is_not_complete_yet_is_named_and_not_searched() {
        use crate::environments::workspaces::testing::ConnectedFolder;
        let record = ConnectedFolder::new("machine").await.record();
        let library = |synced| {
            let mut record = record.clone();
            record.sync.synced = synced;
            record
        };
        let found = |directory, record| {
            let places = places(&machine("/work", Some("/home/dev")), directory, &[record]);
            let places = places.unwrap();
            (texts(&places.folders), texts(&places.incomplete))
        };
        let of = |paths: &[&str]| {
            paths
                .iter()
                .map(|path| path.to_string())
                .collect::<Vec<_>>()
        };
        let synced = environments::WorkspaceSynced {
            state: 1,
            revision: 1,
            snapshot_ref: harness::BlobRef::from_bytes(b"tree"),
        };
        assert_eq!(
            found(None, library(Some(synced))),
            (of(&["/work", "/home/dev", "/work/library"]), of(&[]))
        );
        assert_eq!(
            found(None, library(None)),
            (of(&["/work", "/home/dev"]), of(&["/work/library"]))
        );
        // The directory of the session is in it, and may be there only in part.
        assert_eq!(
            found(Some("library/docs"), library(None)),
            (of(&["/home/dev"]), of(&["/work/library"]))
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn many_folders_are_searched_in_order_and_not_without_the_directory() {
        use environment_client::ConnectOptions;
        use environment_daemon::config::{DaemonConfig, ListenAddr};

        // Unix socket paths are short.
        let files = tempfile::Builder::new()
            .prefix("ls-src-")
            .tempdir_in("/tmp")
            .unwrap();
        let root = files.path().canonicalize().unwrap();
        let work = root.join("work");
        let socket = root.join("daemon.sock");
        std::fs::create_dir(&work).unwrap();
        let daemon = environment_daemon::DaemonRuntime::new(DaemonConfig {
            listen: Some(ListenAddr::Unix(socket.clone())),
            cwd: work.clone(),
            fs_root: root.clone(),
            state_dir: root.join("state"),
            read_only_fs: true,
            registration: None,
            scrubbed_env: Vec::new(),
        })
        .unwrap();
        tokio::spawn(environment_daemon::server::run(daemon.clone()));
        let endpoint = format!("unix://{}", socket.display());
        let (client, initialized) = loop {
            let info = environment_protocol::handshake::ImplementationInfo::new("test");
            match DataClient::connect_initialized(&endpoint, ConnectOptions::new(info.unwrap()))
                .await
            {
                Ok(connected) => break connected,
                Err(_) => tokio::time::sleep(Duration::from_millis(20)).await,
            }
        };
        let path = |path: std::path::PathBuf| EnvironmentPath::new(path.to_str().unwrap()).unwrap();
        // More than two requests carry, in an order that is not that of their names.
        let folders: Vec<_> = (0..40)
            .rev()
            .map(|index| path(root.join(format!("folder-{index:02}"))))
            .collect();
        for folder in &folders {
            let skill = std::path::Path::new(folder.as_str()).join(".agents/skills/one");
            std::fs::create_dir_all(&skill).unwrap();
            std::fs::write(skill.join("SKILL.md"), "text").unwrap();
        }
        let mut connection = SourceConnection {
            client,
            initialized,
            places: Places {
                directory: path(work),
                folders,
                incomplete: Vec::new(),
            },
            identity: String::new(),
        };
        let query =
            || tools::environment::sources::scan_query(&connection.places.folders, "skills");
        let scan = connection.scan(query().unwrap()).await.unwrap();
        let found: Vec<_> = scan
            .roots
            .iter()
            .filter_map(|root| match root {
                ScanRootResult::Complete { path, .. } => Some(path.as_str().to_owned()),
                _ => None,
            })
            .collect();
        let expected: Vec<_> = connection
            .places
            .folders
            .iter()
            .map(|folder| format!("{}/.agents/skills", folder.as_str()))
            .collect();
        assert_eq!(found, expected);

        let query = query().unwrap();
        connection.places.directory = path(root.join("gone"));
        let error = connection.scan(query.clone()).await.unwrap_err();
        assert!(error.contains("/gone does not exist"), "{error}");
        connection.places.incomplete = vec![path(root.join("gone"))];
        let error = connection.scan(query).await.unwrap_err();
        assert!(error.contains("is not complete yet"), "{error}");
        daemon.shutdown().cancel();
    }
}
