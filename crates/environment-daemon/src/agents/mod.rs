//! Supervision for the environment's configured line-protocol agents.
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

use environment_protocol::{
    data::agent::{
        AgentInstanceState, AgentLimits, AgentSendOutcome, ReadAgentParams, ReadAgentResponse,
        SendAgentParams, SendAgentResponse, StartAgentParams, StartAgentResponse, StopAgentParams,
        StopAgentResponse,
    },
    error::{PreconditionReason, ProtocolError},
    ids::{AgentId, AgentInstanceId, DaemonInstanceId},
};
use tokio::{
    io::AsyncWriteExt,
    process::{Child, ChildStdin},
    sync::{Mutex as AsyncMutex, watch},
    time::{Instant, sleep_until, timeout, timeout_at},
};
use tokio_util::sync::CancellationToken;

use crate::{
    ActivityClock,
    config::AgentLaunch,
    dispatch::RequestContext,
    exec::outcome::exit_status,
    filesystem::Confinement,
    process_group::{Group, GroupSignal, OUTPUT_DRAIN_GRACE},
};
use lease::ReadLease;
use store::{AgentStore, SendReservation, StartReservation};

/// Beyond the stop grace and the pipe drain grace, how long a shutdown waits
/// for stopped instances to commit their final state before it kills what
/// remains and records it as interrupted.
const SHUTDOWN_SETTLE_MARGIN: Duration = Duration::from_secs(2);

pub(crate) struct AgentConfig {
    pub cwd: PathBuf,
    pub state_dir: PathBuf,
    pub confinement: Arc<Confinement>,
    pub scrubbed_env: Vec<String>,
    pub instance_id: DaemonInstanceId,
    pub limits: AgentLimits,
    pub max_wait_ms: u64,
    pub definitions: BTreeMap<AgentId, AgentLaunch>,
    pub activity: Arc<ActivityClock>,
}

#[derive(Clone)]
pub(crate) struct AgentManager {
    inner: Arc<Manager>,
}

struct Manager {
    config: AgentConfig,
    store: AgentStore,
    // Serialize acquisition and release of a process handle with actor shutdown.
    lifecycle: AsyncMutex<()>,
    live: Mutex<BTreeMap<AgentInstanceId, Arc<Instance>>>,
    // Refuses new starts once a shutdown begins.
    closing: CancellationToken,
    // Abandons supervision after a graceful shutdown ran out of time.
    abandon: CancellationToken,
    // Signalled whenever an instance's output settles.
    settled: watch::Sender<()>,
}

struct Instance {
    id: AgentInstanceId,
    group: Group,
    // One writer at a time owns the receipt reservation, the complete line
    // write and the outcome commit. Readers and stop never take this mutex.
    stdin: AsyncMutex<Option<ChildStdin>>,
    changed: watch::Sender<()>,
    space: watch::Sender<()>,
    stop: CancellationToken,
    swept: CancellationToken,
    finished: CancellationToken,
    output_settled: AtomicBool,
    commit_error: Mutex<Option<ProtocolError>>,
    lease: ReadLease,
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
        id: &AgentInstanceId,
        state: AgentInstanceState,
    ) -> Result<AgentInstanceState, ProtocolError> {
        if let Some(live) = self.live().get(id) {
            live.check_commit()?;
            return Ok(state);
        }
        if !is_terminal(&state) {
            self.store
                .set_state(id, AgentInstanceState::Interrupted {})
                .await?;
            return Ok(AgentInstanceState::Interrupted {});
        }
        Ok(state)
    }

    fn live(&self) -> MutexGuard<'_, BTreeMap<AgentInstanceId, Arc<Instance>>> {
        self.live
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    // Called with the lifecycle lock. Moves a running instance to stopping
    // and starts its graceful termination; other states are returned as is.
    async fn stop_locked(&self, id: &AgentInstanceId) -> Result<AgentInstanceState, ProtocolError> {
        let previous = self.store.state(id).await?;
        let mut state = self.settled_state(id, previous).await?;
        let live = self.live().get(id).cloned();
        if let Some(live) = live
            && matches!(state, AgentInstanceState::Running {})
        {
            state = AgentInstanceState::Stopping {};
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
                "lightspeed-envd: recording the stop of agent {} ({why}): {error}",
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

impl AgentManager {
    pub(crate) fn has_store(state_dir: &Path) -> bool {
        AgentStore::exists(&state_dir.join("agents"))
    }

    pub(crate) fn new(config: AgentConfig) -> anyhow::Result<Self> {
        let store = AgentStore::open(&config.state_dir.join("agents"), config.limits.clone())?;
        Ok(Self {
            inner: Arc::new(Manager {
                config,
                store,
                lifecycle: AsyncMutex::new(()),
                live: Mutex::default(),
                closing: CancellationToken::new(),
                abandon: CancellationToken::new(),
                settled: watch::channel(()).0,
            }),
        })
    }

    pub(crate) fn running_count(&self) -> u32 {
        u32::try_from(self.inner.running_count()).unwrap_or(u32::MAX)
    }

    /// Wait until no instance is running, for at most `max`. True once none is.
    pub(crate) async fn wait_until_settled(&self, max: Duration) -> bool {
        let mut settled = self.inner.settled.subscribe();
        timeout(max, async {
            while self.inner.running_count() > 0 {
                // The manager owns the sender, so this never closes.
                let _ = settled.changed().await;
            }
        })
        .await
        .is_ok()
    }

    /// Refuse new starts, stop every live instance through the `agent/stop`
    /// path (terminate, grace, kill) and wait for their final states. What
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
        params: StartAgentParams,
    ) -> Result<StartAgentResponse, ProtocolError> {
        let manager = self.inner.clone();
        let _admission = manager.lifecycle.lock().await;
        if manager.closing.is_cancelled() {
            return Err(ProtocolError::failed_precondition(
                PreconditionReason::EnvironmentClosed,
                "environment is closing",
            ));
        }
        manager.store.expire(store::now_ms()).await?;
        let definition = manager.config.definitions.get(&params.agent_id);
        match manager
            .store
            .reserve_start(&params, definition.is_some())
            .await?
        {
            StartReservation::Existing(state) => {
                let state = manager.settled_state(&params.instance_id, state).await?;
                return Ok(StartAgentResponse { state });
            }
            StartReservation::New => {}
        }
        let definition = definition.expect("new reservations require a configured agent");
        // Errors after reservation settle the same durable start identity.
        let started = async {
            let cwd = match &params.cwd {
                Some(cwd) => manager.config.confinement.resolve_directory(cwd)?,
                None => manager.config.cwd.clone(),
            };
            launch::spawn(
                definition,
                &cwd,
                &manager.config.scrubbed_env,
                &params.instance_id,
                &manager.config.instance_id,
                &manager.store,
            )
            .await
        }
        .await;
        let (mut child, group) = match started {
            Ok(spawned) => spawned,
            Err(error) => {
                let state = AgentInstanceState::Failed { error };
                manager
                    .store
                    .set_state(&params.instance_id, state.clone())
                    .await?;
                return Ok(StartAgentResponse { state });
            }
        };
        let state = AgentInstanceState::Running {};
        if let Err(error) = manager
            .store
            .set_state(&params.instance_id, state.clone())
            .await
        {
            group.signal(GroupSignal::Kill);
            let _ = child.kill().await;
            return Err(error);
        }
        let instance = Arc::new(Instance {
            id: params.instance_id.clone(),
            group,
            stdin: AsyncMutex::new(child.stdin.take()),
            changed: watch::channel(()).0,
            space: watch::channel(()).0,
            stop: CancellationToken::new(),
            swept: CancellationToken::new(),
            finished: CancellationToken::new(),
            output_settled: AtomicBool::new(false),
            commit_error: Mutex::default(),
            lease: ReadLease::new(
                Duration::from_millis(manager.config.limits.read_lease_ms),
                Instant::now(),
            ),
        });
        manager.live().insert(params.instance_id, instance.clone());
        tokio::spawn(enforce_read_lease(manager.clone(), instance.clone()));
        tokio::spawn(supervise(manager.clone(), instance, child));
        Ok(StartAgentResponse { state })
    }

    pub(crate) async fn send(
        &self,
        _ctx: &RequestContext,
        params: SendAgentParams,
    ) -> Result<SendAgentResponse, ProtocolError> {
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
        match manager.store.reserve_send(&params, open).await? {
            SendReservation::Recorded(outcome) => return Ok(SendAgentResponse { outcome }),
            SendReservation::Pending => {
                // No other writer can be in flight with this lock. A pending
                // reservation here means the previous outcome was not saved.
                manager
                    .store
                    .finish_send(
                        &params.instance_id,
                        &params.operation_id,
                        AgentSendOutcome::Unknown,
                    )
                    .await?;
                return Ok(SendAgentResponse {
                    outcome: AgentSendOutcome::Unknown,
                });
            }
            SendReservation::New => {}
        }
        let stdin = input.expect("only an open writer can reserve a send");
        let write = async {
            stdin.write_all(params.data.as_bytes()).await?;
            stdin.write_all(b"\n").await
        };
        let instance = live.as_ref().expect("new sends require a live instance");
        let complete = tokio::select! {
            biased;
            result = write => result.is_ok(),
            _ = instance.swept.cancelled() => false,
            _ = manager.abandon.cancelled() => false,
        };
        let outcome = if complete {
            AgentSendOutcome::Written
        } else {
            writer.as_mut().expect("writer held").take();
            AgentSendOutcome::Unknown
        };
        manager
            .store
            .finish_send(&params.instance_id, &params.operation_id, outcome)
            .await?;
        Ok(SendAgentResponse { outcome })
    }

    pub(crate) async fn read(
        &self,
        ctx: &RequestContext,
        mut params: ReadAgentParams,
    ) -> Result<ReadAgentResponse, ProtocolError> {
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

    async fn instance(&self, id: &AgentInstanceId) -> Result<Option<Arc<Instance>>, ProtocolError> {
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
        params: StopAgentParams,
    ) -> Result<StopAgentResponse, ProtocolError> {
        let manager = &self.inner;
        let _transition = manager.lifecycle.lock().await;
        let state = manager.stop_locked(&params.instance_id).await?;
        Ok(StopAgentResponse { state })
    }
}

fn is_terminal(state: &AgentInstanceState) -> bool {
    !matches!(
        state,
        AgentInstanceState::Starting {}
            | AgentInstanceState::Running {}
            | AgentInstanceState::Stopping {}
    )
}

async fn supervise(manager: Arc<Manager>, instance: Arc<Instance>, mut child: Child) {
    let stdout = child.stdout.take().expect("agent stdout is piped");
    let stderr = child.stderr.take().expect("agent stderr is piped");
    let group = &instance.group;
    let grace = Duration::from_millis(manager.config.limits.stop_grace_ms);
    let failed = CancellationToken::new();
    let capture_stdout = async {
        let result = capture::stdout(stdout, &manager, &instance).await;
        if result.is_err() {
            failed.cancel();
        }
        result
    };
    let capture_stderr = async {
        let result = capture::stderr(stderr, &manager, &instance).await;
        if result.is_err() {
            failed.cancel();
        }
        result
    };
    let wait = async {
        let status = tokio::select! {
            status = child.wait() => status,
            _ = failed.cancelled() => {
                group.signal(GroupSignal::Kill);
                child.wait().await
            },
            _ = instance.stop.cancelled() => {
                // Reap the root concurrently so its zombie cannot consume
                // the full graceful-stop budget.
                tokio::join!(child.wait(), group.clone().terminate(grace)).0
            }
        };
        // A naturally exiting root can leave a descendant holding its pipes.
        group.clone().terminate(grace).await;
        instance.swept.cancel();
        status.map_err(|error| ProtocolError::process_failed(format!("wait for agent: {error}")))
    };
    let settled = tokio::select! {
        biased;
        _ = manager.abandon.cancelled() => None,
        result = async { tokio::join!(wait, capture_stdout, capture_stderr) } => Some(result),
    };
    let state = match settled {
        Some((status, stdout, stderr)) => match stdout.and(stderr).and(status) {
            Ok(status) => AgentInstanceState::Exited {
                exit: exit_status(status),
            },
            Err(error) => AgentInstanceState::Failed { error },
        },
        None => {
            group.signal(GroupSignal::Kill);
            let _ = child.kill().await;
            instance.swept.cancel();
            AgentInstanceState::Interrupted {}
        }
    };
    // A send that already reserved an operation must finish its receipt
    // before retries can observe the instance without its exclusive writer.
    instance.stdin.lock().await.take();
    manager.config.activity.touch();
    instance.output_settled.store(true, Ordering::Release);
    manager.settled.send_replace(());
    let mut reported_failure = false;
    loop {
        {
            let _transition = manager.lifecycle.lock().await;
            let state = if matches!(state, AgentInstanceState::Exited { .. })
                && instance.stop.is_cancelled()
            {
                AgentInstanceState::Stopped {}
            } else {
                state.clone()
            };
            match manager.store.set_state(&instance.id, state).await {
                Ok(()) => break,
                Err(error) => {
                    if !reported_failure {
                        eprintln!(
                            "lightspeed-envd: committing terminal state of agent {}: {error}",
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

/// Stop a running instance once neither `agent/read` nor `agent/send` has
/// renewed its lease for the lease duration. Its owner is presumed gone.
async fn enforce_read_lease(manager: Arc<Manager>, instance: Arc<Instance>) {
    loop {
        // A held lease is renewed on release, so re-check one lease later.
        let expires = instance.lease.expires_at().unwrap_or_else(|| {
            Instant::now() + Duration::from_millis(manager.config.limits.read_lease_ms)
        });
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
                "lightspeed-envd: stopping agent {}: no read or send within its read lease",
                instance.id
            );
            manager.stop_unrequested(&instance, "read lease").await;
            return;
        }
    }
}
