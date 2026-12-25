//! Supervision for the environment's configured line-protocol servers:
//! agent servers and MCP servers alike. envd moves their lines and never
//! interprets them.
//! Instance and operation identities are durable. Handles in this process
//! provide pipes and wakeups, and are never a source of replay decisions.

mod capture;
mod launch;
mod lease;
mod store;

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

#[cfg(not(windows))]
use environment_protocol::ids::DaemonInstanceId;
use environment_protocol::{
    data::server::{
        JournalRelease, ReadServerParams, ReadServerResponse, SERVER_KEY_ENV, SendServerParams,
        SendServerResponse, ServerInstanceSelection, ServerInstanceState, ServerLimits,
        ServerSendOutcome, StartServerParams, StartServerResponse, StopServerParams,
        StopServerResponse,
    },
    error::{PreconditionReason, ProtocolError},
    ids::{ServerDriverId, ServerInstanceId, ServerName},
};
use tokio::{
    sync::{Mutex as AsyncMutex, watch},
    time::{Instant, sleep_until, timeout, timeout_at},
};
use tokio_util::sync::CancellationToken;

use crate::{
    ActivityClock,
    config::{ServerLaunch, is_scrubbed_env_name},
    dispatch::RequestContext,
    exec::{outcome::exit_status, same_env_name, validate_secret_env_entry},
    filesystem::Confinement,
    process_group::{Group, GroupSignal, OUTPUT_DRAIN_GRACE},
    redaction::redactions_for_secret_env,
};
use lease::ReadLease;
use store::{Reserved, SendReservation, ServerStore, StartReservation};

/// Beyond the stop grace and the pipe drain grace, how long a shutdown waits
/// for stopped instances to commit their final state before it kills what
/// remains and records it as interrupted.
const SHUTDOWN_SETTLE_MARGIN: Duration = Duration::from_secs(2);

pub(crate) struct ServerConfig {
    pub cwd: PathBuf,
    pub state_dir: PathBuf,
    pub confinement: Arc<Confinement>,
    pub scrubbed_env: Vec<String>,
    #[cfg(not(windows))]
    pub instance_id: DaemonInstanceId,
    pub limits: ServerLimits,
    pub max_wait_ms: u64,
    pub definitions: BTreeMap<(ServerDriverId, ServerName), ServerLaunch>,
    pub activity: Arc<ActivityClock>,
}

#[derive(Clone)]
pub(crate) struct ServerManager {
    inner: Arc<Manager>,
}

struct Manager {
    config: ServerConfig,
    store: ServerStore,
    // Serialize acquisition and release of a process handle with actor shutdown.
    lifecycle: AsyncMutex<()>,
    live: Mutex<BTreeMap<ServerInstanceId, Arc<Instance>>>,
    // Refuses new starts once a shutdown begins.
    closing: CancellationToken,
    // Abandons supervision after a graceful shutdown ran out of time.
    abandon: CancellationToken,
}

struct Instance {
    id: ServerInstanceId,
    group: Group,
    // One writer at a time owns the receipt reservation, the complete line
    // write and the outcome commit. Readers and stop never take this mutex.
    stdin: AsyncMutex<Option<launch::Stdin>>,
    changed: watch::Sender<()>,
    space: watch::Sender<()>,
    stop: CancellationToken,
    swept: CancellationToken,
    finished: CancellationToken,
    output_settled: AtomicBool,
    commit_error: Mutex<Option<ProtocolError>>,
    // The read lease, or the idle window of a keyed instance.
    lease: ReadLease,
    // Time, not an acknowledgement, frees this instance's journal.
    timed: bool,
}

impl Instance {
    fn check_commit(&self) -> Result<(), ProtocolError> {
        match self
            .commit_error
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            Some(error) => Err(error.clone()),
            None => Ok(()),
        }
    }
}

impl Manager {
    // Called with the lifecycle lock. An unowned live row can remain if a
    // launch failed while the storage for its final state was unavailable.
    async fn settled_state(
        &self,
        id: &ServerInstanceId,
        state: ServerInstanceState,
    ) -> Result<ServerInstanceState, ProtocolError> {
        if let Some(live) = self.live().get(id) {
            live.check_commit()?;
            return Ok(state);
        }
        if !is_terminal(&state) {
            self.store
                .set_state(id, ServerInstanceState::Interrupted {})
                .await?;
            return Ok(ServerInstanceState::Interrupted {});
        }
        Ok(state)
    }

    fn live(&self) -> MutexGuard<'_, BTreeMap<ServerInstanceId, Arc<Instance>>> {
        self.live
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    // Called with the lifecycle lock. Moves a running instance to stopping
    // and starts its graceful termination; other states are returned as is.
    async fn stop_locked(
        &self,
        id: &ServerInstanceId,
    ) -> Result<ServerInstanceState, ProtocolError> {
        let previous = self.store.state(id).await?;
        let mut state = self.settled_state(id, previous).await?;
        let live = self.live().get(id).cloned();
        if let Some(live) = live
            && matches!(state, ServerInstanceState::Running {})
        {
            state = ServerInstanceState::Stopping {};
            self.store.set_state(&live.id, state.clone()).await?;
            live.stop.cancel();
            live.changed.send_replace(());
        }
        Ok(state)
    }

    // Stops an instance outside a request. A storage failure cannot keep the
    // tree alive: termination starts anyway and the supervisor commits the
    // final state.
    async fn stop_unrequested(&self, instance: &Instance, why: &str) {
        let _transition = self.lifecycle.lock().await;
        if let Err(error) = self.stop_locked(&instance.id).await {
            eprintln!(
                "lightspeed-envd: recording the stop of server {} ({why}): {error}",
                instance.id
            );
            instance.stop.cancel();
            instance.changed.send_replace(());
        }
    }

    fn running_count(&self) -> usize {
        self.live()
            .values()
            .filter(|instance| !instance.output_settled.load(Ordering::Acquire))
            .count()
    }
}

impl ServerManager {
    pub(crate) fn has_records(state_dir: &Path) -> anyhow::Result<bool> {
        ServerStore::has_records(state_dir)
    }

    pub(crate) fn new(config: ServerConfig) -> anyhow::Result<Self> {
        let store = ServerStore::open(&config.state_dir, config.limits.clone())?;
        Ok(Self {
            inner: Arc::new(Manager {
                config,
                store,
                lifecycle: AsyncMutex::new(()),
                live: Mutex::default(),
                closing: CancellationToken::new(),
                abandon: CancellationToken::new(),
            }),
        })
    }

    pub(crate) fn running_count(&self) -> u32 {
        u32::try_from(self.inner.running_count()).unwrap_or(u32::MAX)
    }

    /// Refuse new starts, stop every live instance through the `server/stop`
    /// path and wait for their final states. What
    /// has not settled within the stop and drain graces is killed and
    /// recorded as interrupted.
    pub(crate) async fn shutdown_and_wait(&self) {
        let manager = &self.inner;
        manager.closing.cancel();
        // Wait for an admitted launch to install its supervisor before
        // snapshotting handles. Later starts observe the shutdown token.
        let active: Vec<_> = {
            let _admission = manager.lifecycle.lock().await;
            manager.live().values().cloned().collect()
        };
        for instance in &active {
            manager.stop_unrequested(instance, "daemon shutdown").await;
        }
        let settle = Duration::from_millis(manager.config.limits.stop_grace_ms)
            + OUTPUT_DRAIN_GRACE
            + SHUTDOWN_SETTLE_MARGIN;
        let finished = async {
            for instance in &active {
                instance.finished.cancelled().await;
            }
        };
        if timeout(settle, finished).await.is_err() {
            manager.abandon.cancel();
            for instance in &active {
                instance.finished.cancelled().await;
            }
        }
    }

    pub(crate) async fn start(
        &self,
        _ctx: &RequestContext,
        mut params: StartServerParams,
    ) -> Result<StartServerResponse, ProtocolError> {
        let manager = self.inner.clone();
        let definition = manager
            .config
            .definitions
            .get(&(params.driver.clone(), params.name.clone()));
        // Reservations and their retry identity contain launch metadata only.
        let secret_env = std::mem::take(&mut params.secret_env);
        let reserved = loop {
            let admission = manager.lifecycle.lock().await;
            if manager.closing.is_cancelled() {
                return Err(ProtocolError::failed_precondition(
                    PreconditionReason::EnvironmentClosed,
                    "environment is closing",
                ));
            }
            let now_ms = store::now_ms();
            manager.store.expire(now_ms).await?;
            match manager
                .store
                .reserve_start(&params, definition.is_some(), now_ms)
                .await?
            {
                StartReservation::New(reserved) => break (reserved, admission),
                StartReservation::Existing(reserved, state) => {
                    let state = manager.settled_state(&reserved.id, state).await?;
                    if reserved.keyed.is_none() {
                        return Ok(StartServerResponse { state, keyed: None });
                    }
                    // A key answers with a usable process or its next
                    // generation, never with one that is ending or gone.
                    match state {
                        ServerInstanceState::Starting {} | ServerInstanceState::Running {} => {
                            // Asking for the instance is use: the caller's
                            // send must not find it stopped a moment later.
                            if let Some(live) = manager.live().get(&reserved.id) {
                                drop(live.lease.hold());
                            }
                            return Ok(StartServerResponse {
                                state,
                                keyed: reserved.keyed,
                            });
                        }
                        ServerInstanceState::Stopping {} => {
                            let live = manager.live().get(&reserved.id).cloned();
                            drop(admission);
                            if let Some(live) = live {
                                live.finished.cancelled().await;
                            }
                        }
                        _ => {}
                    }
                }
            }
        };
        let (reserved, _admission) = reserved;
        let Reserved {
            id,
            keyed,
            idle_stop_ms,
            release,
        } = reserved;
        let definition = definition.expect("new reservations require a configured server");
        // Errors after reservation settle the same durable start identity.
        let redactions = redactions_for_secret_env(&secret_env);
        let started = async {
            for (name, value) in &secret_env {
                validate_secret_env_entry(name, value, "secretEnv")?;
                if is_scrubbed_env_name(name) || same_env_name(name, SERVER_KEY_ENV) {
                    return Err(ProtocolError::invalid_field(
                        "secretEnv",
                        format!("{name} is reserved by envd"),
                    ));
                }
                if definition
                    .env
                    .keys()
                    .any(|other| same_env_name(name, other))
                {
                    return Err(ProtocolError::invalid_field(
                        "secretEnv",
                        format!("{name} is also set by the server definition"),
                    ));
                }
                #[cfg(windows)]
                if secret_env
                    .keys()
                    .take_while(|other| *other != name)
                    .any(|other| same_env_name(name, other))
                {
                    return Err(ProtocolError::invalid_field(
                        "secretEnv",
                        "Windows environment variable names collide ignoring case",
                    ));
                }
            }
            let key = match &params.instance {
                ServerInstanceSelection::Key { key, .. } => Some(key),
                ServerInstanceSelection::Id { .. } => None,
            };
            #[cfg(windows)]
            {
                let cwd = crate::exec::pin_cwd(
                    &manager.config.confinement,
                    params.cwd.as_ref(),
                    &manager.config.cwd,
                )?;
                launch::spawn(
                    definition,
                    cwd.path(),
                    &manager.config.scrubbed_env,
                    key,
                    secret_env,
                )
                .await
            }
            #[cfg(not(windows))]
            {
                let cwd = match &params.cwd {
                    Some(cwd) => manager.config.confinement.resolve_directory(cwd)?,
                    None => manager.config.cwd.clone(),
                };
                launch::spawn(
                    definition,
                    &cwd,
                    &manager.config,
                    key,
                    &secret_env,
                    &id,
                    &manager.store,
                )
                .await
            }
        }
        .await;
        let (mut child, group) = match started {
            Ok(spawned) => spawned,
            Err(error) => {
                let state = ServerInstanceState::Failed { error };
                manager.store.set_state(&id, state.clone()).await?;
                return Ok(StartServerResponse { state, keyed });
            }
        };
        let state = ServerInstanceState::Running {};
        if let Err(error) = manager.store.set_state(&id, state.clone()).await {
            launch::kill(&mut child.process, &group).await;
            return Err(error);
        }
        let lease = idle_stop_ms.unwrap_or(manager.config.limits.read_lease_ms);
        let instance = Arc::new(Instance {
            id: id.clone(),
            group,
            stdin: AsyncMutex::new(child.stdin.take()),
            changed: watch::channel(()).0,
            space: watch::channel(()).0,
            stop: CancellationToken::new(),
            swept: CancellationToken::new(),
            finished: CancellationToken::new(),
            output_settled: AtomicBool::new(false),
            commit_error: Mutex::default(),
            lease: ReadLease::new(Duration::from_millis(lease), Instant::now()),
            timed: release == JournalRelease::Timed,
        });
        manager.live().insert(id, instance.clone());
        tokio::spawn(enforce_read_lease(manager.clone(), instance.clone()));
        tokio::spawn(supervise(manager.clone(), instance, child, redactions));
        Ok(StartServerResponse { state, keyed })
    }

    pub(crate) async fn send(
        &self,
        _ctx: &RequestContext,
        params: SendServerParams,
    ) -> Result<SendServerResponse, ProtocolError> {
        let manager = &self.inner;
        let live = self.instance(&params.instance_id).await?;
        let _lease = live.as_ref().map(|instance| instance.lease.hold());
        let mut writer = match &live {
            Some(instance) => Some(instance.stdin.lock().await),
            None => None,
        };
        let input = writer.as_mut().and_then(|guard| guard.as_mut());
        let open = input.is_some()
            && live
                .as_ref()
                .is_some_and(|instance| !instance.swept.is_cancelled());
        let written_after = match manager.store.reserve_send(&params, open).await? {
            SendReservation::Recorded {
                outcome,
                written_after,
                recorded_on,
            } => {
                return Ok(SendServerResponse {
                    outcome,
                    written_after,
                    recorded_on,
                    replayed: true,
                });
            }
            SendReservation::Pending { written_after } => {
                // No other writer can be in flight with this lock. A pending
                // reservation here means the previous outcome was not saved.
                manager
                    .store
                    .finish_send(
                        &params.instance_id,
                        &params.operation_id,
                        ServerSendOutcome::Unknown,
                    )
                    .await?;
                return Ok(SendServerResponse {
                    outcome: ServerSendOutcome::Unknown,
                    written_after,
                    recorded_on: None,
                    replayed: true,
                });
            }
            SendReservation::New { written_after } => written_after,
        };
        let stdin = input.expect("only an open writer can reserve a send");
        let write = launch::write_line(stdin, params.data.as_bytes());
        let instance = live.as_ref().expect("new sends require a live instance");
        let complete = tokio::select! {
            biased;
            result = write => result.is_ok(),
            _ = instance.swept.cancelled() => false,
            _ = manager.abandon.cancelled() => false,
        };
        let outcome = if complete {
            ServerSendOutcome::Written
        } else {
            writer.as_mut().expect("writer held").take();
            ServerSendOutcome::Unknown
        };
        manager
            .store
            .finish_send(&params.instance_id, &params.operation_id, outcome)
            .await?;
        Ok(SendServerResponse {
            outcome,
            written_after,
            recorded_on: None,
            replayed: false,
        })
    }

    pub(crate) async fn read(
        &self,
        ctx: &RequestContext,
        mut params: ReadServerParams,
    ) -> Result<ReadServerResponse, ProtocolError> {
        let manager = &self.inner;
        if params.wait_ms > manager.config.max_wait_ms {
            return Err(ProtocolError::above_ceiling(
                "waitMs",
                params.wait_ms,
                manager.config.max_wait_ms,
            ));
        }
        let deadline = Instant::now() + Duration::from_millis(params.wait_ms);
        let live = self.instance(&params.instance_id).await?;
        let _lease = live.as_ref().map(|instance| instance.lease.hold());
        let mut changes = live.as_ref().map(|live| live.changed.subscribe());
        loop {
            if let Some(instance) = &live {
                instance.check_commit()?;
            }
            let page = if let Some(instance) = &live
                && params.ack.is_some()
            {
                // A read is abortable. Commit and wake the producer in one
                // task even if the caller drops this future during SQLite I/O.
                let store = manager.store.clone();
                let request = params.clone();
                let space = instance.space.clone();
                params.ack = None;
                tokio::spawn(async move {
                    let page = store.read(&request).await?;
                    space.send_replace(());
                    Ok::<_, ProtocolError>(page)
                })
                .await
                .map_err(|e| ProtocolError::internal(e.to_string()))??
            } else {
                manager.store.read(&params).await?
            };
            if !page.entries.is_empty() || is_terminal(&page.state) || Instant::now() >= deadline {
                return Ok(page);
            }
            let Some(changes) = &mut changes else {
                return Ok(page);
            };
            tokio::select! {
                _ = ctx.cancel.cancelled() => return Err(ProtocolError::cancelled()),
                change = timeout_at(deadline, changes.changed()) => {
                    if change.is_err() { return manager.store.read(&params).await; }
                }
            }
        }
    }

    async fn instance(
        &self,
        id: &ServerInstanceId,
    ) -> Result<Option<Arc<Instance>>, ProtocolError> {
        if let Some(instance) = self.inner.live().get(id).cloned() {
            instance.check_commit()?;
            return Ok(Some(instance));
        }
        let _admission = self.inner.lifecycle.lock().await;
        let state = self.inner.store.state(id).await?;
        self.inner.settled_state(id, state).await?;
        Ok(self.inner.live().get(id).cloned())
    }

    pub(crate) async fn stop(
        &self,
        _ctx: &RequestContext,
        params: StopServerParams,
    ) -> Result<StopServerResponse, ProtocolError> {
        let manager = &self.inner;
        let _transition = manager.lifecycle.lock().await;
        let state = manager.stop_locked(&params.instance_id).await?;
        Ok(StopServerResponse { state })
    }
}

fn is_terminal(state: &ServerInstanceState) -> bool {
    !matches!(
        state,
        ServerInstanceState::Starting {}
            | ServerInstanceState::Running {}
            | ServerInstanceState::Stopping {}
    )
}

async fn supervise(
    manager: Arc<Manager>,
    instance: Arc<Instance>,
    child: launch::Child,
    redactions: Vec<Vec<u8>>,
) {
    let launch::Child {
        mut process,
        stdout,
        stderr,
        ..
    } = child;
    let group = &instance.group;
    let grace = Duration::from_millis(manager.config.limits.stop_grace_ms);
    let failed = CancellationToken::new();
    let capture_stdout = async {
        let result = capture::stdout(stdout, &manager, &instance, &redactions).await;
        if result.is_err() {
            failed.cancel();
        }
        result
    };
    let capture_stderr = async {
        let result = capture::stderr(stderr, &manager, &instance, &redactions).await;
        if result.is_err() {
            failed.cancel();
        }
        result
    };
    let wait = async {
        let status = tokio::select! {
            status = process.wait() => status,
            _ = failed.cancelled() => {
                group.signal(GroupSignal::Kill);
                process.wait().await
            },
            _ = instance.stop.cancelled() => {
                // Reap the root concurrently so its zombie cannot consume
                // the full graceful-stop budget.
                tokio::join!(process.wait(), group.clone().terminate(grace)).0
            }
        };
        // A naturally exiting root can leave a descendant holding its pipes.
        group.clone().terminate(grace).await;
        instance.swept.cancel();
        status.map_err(|error| ProtocolError::process_failed(format!("wait for server: {error}")))
    };
    let settled = tokio::select! {
        biased;
        _ = manager.abandon.cancelled() => None,
        result = async { tokio::join!(wait, capture_stdout, capture_stderr) } => Some(result),
    };
    let state = match settled {
        Some((status, stdout, stderr)) => match stdout.and(stderr).and(status) {
            Ok(status) => ServerInstanceState::Exited {
                exit: exit_status(status),
            },
            Err(error) => ServerInstanceState::Failed { error },
        },
        None => {
            launch::kill(&mut process, group).await;
            instance.swept.cancel();
            ServerInstanceState::Interrupted {}
        }
    };
    // A send that already reserved an operation must finish its receipt
    // before retries can observe the instance without its exclusive writer.
    instance.stdin.lock().await.take();
    manager.config.activity.touch();
    instance.output_settled.store(true, Ordering::Release);
    let mut reported_failure = false;
    loop {
        {
            let _transition = manager.lifecycle.lock().await;
            let state = if matches!(state, ServerInstanceState::Exited { .. })
                && instance.stop.is_cancelled()
            {
                ServerInstanceState::Stopped {}
            } else {
                state.clone()
            };
            match manager.store.set_state(&instance.id, state).await {
                Ok(()) => break,
                Err(error) => {
                    if !reported_failure {
                        eprintln!(
                            "lightspeed-envd: committing terminal state of server {}: {error}",
                            instance.id
                        );
                        reported_failure = true;
                    }
                    *instance
                        .commit_error
                        .lock()
                        .unwrap_or_else(|e| e.into_inner()) = Some(error);
                    instance.changed.send_replace(());
                }
            }
        }
        // A transient storage failure needs no daemon restart. During shutdown
        // the next opener reconciles a still-live durable row as interrupted.
        tokio::select! {
            _ = manager.abandon.cancelled() => break,
            _ = tokio::time::sleep(Duration::from_secs(1)) => {}
        }
    }
    manager.live().remove(&instance.id);
    instance.changed.send_replace(());
    instance.finished.cancel();
}

/// Stop a running instance once neither `server/read` nor `server/send` has
/// renewed its lease for the lease duration: the read lease, or the idle
/// window of a keyed instance. Its owner is presumed gone.
async fn enforce_read_lease(manager: Arc<Manager>, instance: Arc<Instance>) {
    loop {
        // A held lease is renewed on release, so re-check one lease later.
        let expires = instance
            .lease
            .expires_at()
            .unwrap_or_else(|| Instant::now() + instance.lease.duration());
        tokio::select! {
            _ = instance.stop.cancelled() => return,
            _ = instance.finished.cancelled() => return,
            _ = sleep_until(expires) => {}
        }
        if instance
            .lease
            .expires_at()
            .is_some_and(|expires| expires <= Instant::now())
        {
            eprintln!(
                "lightspeed-envd: stopping server {}: no read or send within its lease",
                instance.id
            );
            manager.stop_unrequested(&instance, "read lease").await;
            return;
        }
    }
}
