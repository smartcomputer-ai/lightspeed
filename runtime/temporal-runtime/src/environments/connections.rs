//! Open connections to machines, shared by the sessions of one universe on a worker.
//!
//! Dialing a machine and introducing the runtime takes several round trips, so a
//! connection stays open for a while after its last use. Holding one decides nothing:
//! every call still passes the use gate of its environment first, and a connection
//! that nobody uses does not keep a machine awake.

use std::{
    collections::HashMap,
    future::Future,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError, Weak,
        atomic::{AtomicU32, Ordering},
    },
    time::Duration,
};

use environment_client::{ClientError, DataClient};
use tokio::time::Instant;

/// How long a connection stays open without use. The relays in front of machines close
/// a quiet connection after 60 seconds, so it has to go before that.
const IDLE_TIMEOUT: Duration = Duration::from_secs(45);
const SWEEP_INTERVAL: Duration = Duration::from_secs(5);
/// Requests a connection keeps free, so that a command can still be stopped when
/// everything else on it waits.
const RESERVED_REQUESTS: u32 = 4;

#[derive(Clone, Default)]
pub struct EnvironmentConnections {
    machines: Arc<Machines>,
}

#[derive(Default)]
struct Machines {
    state: Mutex<MachinesState>,
}

#[derive(Default)]
struct MachinesState {
    by_environment: HashMap<String, Arc<Machine>>,
    /// Somebody looks after idle connections already.
    swept: bool,
}

/// The connections to one machine. Dials take turns, so callers that arrive together
/// share the connection the first of them opens, or the reason why it can't.
#[derive(Default)]
struct Machine {
    dialing: tokio::sync::Mutex<()>,
    last_failure: Mutex<Option<Arc<FailedDial>>>,
    open: Mutex<Vec<Arc<Open>>>,
}

/// What dialing does to a machine that is powered down.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DialPower {
    Wake,
    /// The route asks the provider and refuses, so the machine stays as it is.
    Leave,
}

struct FailedDial {
    power: DialPower,
    error: ClientError,
}

impl FailedDial {
    /// Whether a dial with `power` would have met the same. One that had to leave the
    /// machine asleep says nothing about one that may wake it.
    fn holds_for(&self, power: DialPower) -> bool {
        self.power == DialPower::Wake || power == DialPower::Leave
    }
}

struct Open {
    client: DataClient,
    /// Wall clock, to compare with what was observed about the machine.
    opened_at_ms: i64,
    users: AtomicU32,
    last_used: Mutex<Instant>,
}

impl Open {
    /// Once somebody waited for an answer in vain, nobody else should.
    fn is_usable(&self) -> bool {
        !self.client.is_closed() && !self.client.is_overdue()
    }
}

/// Use of a connection for as long as this value lives.
pub struct ConnectionLease {
    open: Arc<Open>,
}

impl ConnectionLease {
    pub fn client(&self) -> &DataClient {
        &self.open.client
    }
}

impl Drop for ConnectionLease {
    fn drop(&mut self) {
        *lock(&self.open.last_used) = Instant::now();
        self.open.users.fetch_sub(1, Ordering::AcqRel);
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Machine {
    /// A connection with room for another caller. A daemon answers a bounded number
    /// of requests at a time and refuses more.
    fn lease(&self) -> Option<ConnectionLease> {
        let mut open = lock(&self.open);
        open.retain(|open| open.is_usable());
        let open = open.iter().find(|open| {
            open.users.load(Ordering::Acquire)
                < open
                    .client
                    .initialize_response()
                    .limits
                    .max_concurrent_requests
                    .saturating_sub(RESERVED_REQUESTS)
                    .max(1)
        })?;
        open.users.fetch_add(1, Ordering::AcqRel);
        Some(ConnectionLease { open: open.clone() })
    }

    fn last_failure(&self) -> Option<Arc<FailedDial>> {
        lock(&self.last_failure).clone()
    }

    /// Close the connections that were opened before `asleep_at_ms`.
    fn retire(&self, asleep_at_ms: i64) {
        lock(&self.open).retain(|open| {
            let current = open.opened_at_ms > asleep_at_ms;
            if !current {
                close(open.clone());
            }
            current
        });
    }

    fn admit(&self, client: DataClient) -> ConnectionLease {
        let open = Arc::new(Open {
            client,
            opened_at_ms: super::lifecycle::clock_ms(),
            users: AtomicU32::new(1),
            last_used: Mutex::new(Instant::now()),
        });
        lock(&self.open).push(open.clone());
        ConnectionLease { open }
    }
}

impl EnvironmentConnections {
    /// An open connection to the environment, or one that `dial` opens with `power`.
    ///
    /// `asleep_at_ms` is when the machine was last seen powered down. Dialing is what
    /// wakes it, and an older connection may look open for a long time. A newer one is
    /// kept, because the observation can be minutes behind a machine that woke up.
    ///
    /// A dial to a machine that doesn't answer takes long, so its error also goes to
    /// everybody who waited for it.
    pub async fn lease<D>(
        &self,
        environment_id: &str,
        asleep_at_ms: Option<i64>,
        power: DialPower,
        dial: impl FnOnce() -> D,
    ) -> Result<ConnectionLease, ClientError>
    where
        D: Future<Output = Result<DataClient, ClientError>>,
    {
        let machine = self.machine(environment_id);
        if let Some(asleep_at_ms) = asleep_at_ms {
            machine.retire(asleep_at_ms);
        }
        if let Some(lease) = machine.lease() {
            return Ok(lease);
        }
        let known = machine.last_failure();
        let _turn = machine.dialing.lock().await;
        if let Some(lease) = machine.lease() {
            return Ok(lease);
        }
        if let Some(failed) = machine.last_failure()
            && !known.is_some_and(|known| Arc::ptr_eq(&known, &failed))
            && failed.holds_for(power)
        {
            return Err(failed.error.clone());
        }
        match dial().await {
            Ok(client) => Ok(machine.admit(client)),
            Err(error) => {
                *lock(&machine.last_failure) = Some(Arc::new(FailedDial {
                    power,
                    error: error.clone(),
                }));
                Err(error)
            }
        }
    }

    /// Close every connection to an environment that may no longer be used. Calls
    /// still running on them fail.
    pub fn forget(&self, environment_id: &str) {
        let machine = lock(&self.machines.state)
            .by_environment
            .remove(environment_id);
        let Some(machine) = machine else {
            return;
        };
        for open in lock(&machine.open).drain(..) {
            close(open);
        }
    }

    fn machine(&self, environment_id: &str) -> Arc<Machine> {
        let mut state = lock(&self.machines.state);
        if !state.swept {
            state.swept = true;
            tokio::spawn(close_idle(Arc::downgrade(&self.machines)));
        }
        state
            .by_environment
            .entry(environment_id.to_owned())
            .or_default()
            .clone()
    }
}

fn close(open: Arc<Open>) {
    if let Ok(runtime) = tokio::runtime::Handle::try_current() {
        runtime.spawn(async move {
            let _ = open.client.close().await;
        });
    }
}

/// Runs while there are machines to look after. The next first one starts it again.
async fn close_idle(machines: Weak<Machines>) {
    loop {
        tokio::time::sleep(SWEEP_INTERVAL).await;
        let Some(machines) = machines.upgrade() else {
            return;
        };
        let mut state = lock(&machines.state);
        state.by_environment.retain(|_, machine| {
            lock(&machine.open).retain(|open| {
                let idle = open.users.load(Ordering::Acquire) == 0
                    && lock(&open.last_used).elapsed() >= IDLE_TIMEOUT;
                if idle {
                    close(open.clone());
                }
                !idle && open.is_usable()
            });
            // Somebody who holds the machine is about to dial it.
            !lock(&machine.open).is_empty() || Arc::strong_count(machine) > 1
        });
        if state.by_environment.is_empty() {
            state.swept = false;
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use environment_protocol::{
        data::{handshake::InitializeResponse, process::WaitProcessesParams},
        ids::{DaemonInstanceId, ProcessId},
        manifest,
    };
    use futures_util::FutureExt as _;

    use super::*;

    /// A machine that counts its dials. Each connection answers as another daemon
    /// instance, so that a test can tell them apart.
    struct FakeMachine {
        dials: AtomicU32,
        max_concurrent_requests: u32,
    }

    impl FakeMachine {
        fn new(max_concurrent_requests: u32) -> Self {
            Self {
                dials: AtomicU32::new(0),
                max_concurrent_requests,
            }
        }

        fn dials(&self) -> u32 {
            self.dials.load(Ordering::SeqCst)
        }

        async fn dial(&self) -> Result<DataClient, ClientError> {
            let number = self.dials.fetch_add(1, Ordering::SeqCst) + 1;
            let fixture: serde_json::Value = serde_json::from_str(include_str!(
                "../../../../environments/environment-protocol/fixtures/data/initialize.json"
            ))
            .expect("the fixture");
            let mut initialize: InitializeResponse =
                serde_json::from_value(fixture["response"].clone()).expect("a handshake");
            initialize.daemon_instance_id =
                DaemonInstanceId::new(format!("dial-{number}")).expect("an instance id");
            initialize.limits.max_concurrent_requests = self.max_concurrent_requests;
            Ok(DataClient::in_process(initialize, |_| {
                Box::pin(std::future::pending())
            }))
        }

        async fn fail(&self) -> Result<DataClient, ClientError> {
            self.dials.fetch_add(1, Ordering::SeqCst);
            Err(ClientError::Transport("no route".to_owned()))
        }

        async fn lease(&self, connections: &EnvironmentConnections) -> ConnectionLease {
            connections
                .lease("machine", None, DialPower::Wake, || self.dial())
                .await
                .expect("a connection")
        }
    }

    fn name(lease: &ConnectionLease) -> String {
        lease
            .client()
            .initialize_response()
            .daemon_instance_id
            .to_string()
    }

    /// Let the tasks run that close connections.
    async fn settle() {
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn callers_that_arrive_together_share_one_dial() {
        let connections = EnvironmentConnections::default();
        let machine = FakeMachine::new(16);
        let answered = tokio::sync::Notify::new();
        let slow = || async {
            answered.notified().await;
            machine.dial().await
        };

        let first = connections.lease("machine", None, DialPower::Wake, slow);
        let second = connections.lease("machine", None, DialPower::Wake, slow);
        let (first, second, ()) = tokio::join!(first, second, async {
            settle().await;
            answered.notify_one();
        });

        assert_eq!(name(&first.unwrap()), "dial-1");
        assert_eq!(name(&second.unwrap()), "dial-1");
        assert_eq!(machine.dials(), 1);
        // Another machine has connections of its own.
        let other = connections
            .lease("another", None, DialPower::Wake, || machine.dial())
            .await
            .unwrap();
        assert_eq!(name(&other), "dial-2");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_failed_dial_is_forgotten_by_those_who_come_later() {
        let connections = EnvironmentConnections::default();
        let machine = FakeMachine::new(16);
        for _ in 0..2 {
            let failed = connections
                .lease("machine", None, DialPower::Wake, || machine.fail())
                .await;
            assert!(matches!(failed, Err(ClientError::Transport(_))));
        }
        assert_eq!(machine.dials(), 2);
        assert_eq!(name(&machine.lease(&connections).await), "dial-3");
    }

    /// Otherwise the last of many calls to a machine that doesn't answer waits for as
    /// many timeouts.
    #[tokio::test(flavor = "current_thread")]
    async fn callers_that_waited_for_a_failed_dial_share_its_error() {
        use DialPower::{Leave, Wake};
        // The first caller dials, and the others wait for it in this order.
        for (powers, dials) in [
            ([Wake, Wake, Wake], 1),
            ([Wake, Leave, Wake], 1),
            ([Leave, Leave, Leave], 1),
            // The machine may only have been asleep, so whoever may wake it tries.
            ([Leave, Wake, Leave], 2),
            ([Leave, Leave, Wake], 2),
        ] {
            let connections = EnvironmentConnections::default();
            let machine = FakeMachine::new(16);
            let slow = || async {
                settle().await;
                machine.fail().await
            };
            let [first, second, third] =
                powers.map(|power| connections.lease("machine", None, power, slow));
            let (first, second, third) = tokio::join!(first, second, third);
            for failed in [first, second, third] {
                assert!(matches!(failed, Err(ClientError::Transport(_))));
            }
            assert_eq!(machine.dials(), dials, "{powers:?}");
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_connection_without_room_gets_a_second_one_beside_it() {
        let connections = EnvironmentConnections::default();
        let machine = FakeMachine::new(RESERVED_REQUESTS + 2);
        let first = machine.lease(&connections).await;
        let second = machine.lease(&connections).await;
        let third = machine.lease(&connections).await;
        assert_eq!(
            [name(&first), name(&second), name(&third)],
            ["dial-1", "dial-1", "dial-2"]
        );
        drop(second);
        assert_eq!(name(&machine.lease(&connections).await), "dial-1");
        assert_eq!(machine.dials(), 2);
    }

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn a_connection_closes_a_while_after_its_last_use() {
        let connections = EnvironmentConnections::default();
        let machine = FakeMachine::new(16);
        // Once nothing is left to look after, the next connection starts over.
        for round in 1..=2 {
            let lease = machine.lease(&connections).await;
            let client = lease.client().clone();
            tokio::time::sleep(IDLE_TIMEOUT * 3).await;
            assert!(!client.is_closed(), "it is in use");

            drop(lease);
            tokio::time::sleep(IDLE_TIMEOUT - Duration::from_secs(1)).await;
            drop(machine.lease(&connections).await);
            tokio::time::sleep(IDLE_TIMEOUT - Duration::from_secs(1)).await;
            assert!(!client.is_closed(), "every use counts");
            assert_eq!(machine.dials(), round);

            tokio::time::sleep(SWEEP_INTERVAL + Duration::from_secs(2)).await;
            assert!(client.is_closed());
            let state = lock(&connections.machines.state);
            assert!(state.by_environment.is_empty());
            assert!(!state.swept);
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_connection_that_ended_is_replaced() {
        let connections = EnvironmentConnections::default();
        let machine = FakeMachine::new(16);
        let lost = machine.lease(&connections).await;
        lost.client().close().await.unwrap();
        let next = machine.lease(&connections).await;
        assert_eq!(name(&next), "dial-2");
        drop(lost);
        assert_eq!(name(&machine.lease(&connections).await), "dial-2");
    }

    /// Whoever still uses it may finish, and nobody new waits for the same silence.
    #[tokio::test(flavor = "current_thread")]
    async fn a_connection_that_left_somebody_without_an_answer_goes_to_nobody_else() {
        let connections = EnvironmentConnections::default();
        let machine = FakeMachine::new(16);
        let silent = machine.lease(&connections).await;
        let other = machine.lease(&connections).await;
        silent
            .client()
            .call_with_timeout::<manifest::ProcessWait>(
                &WaitProcessesParams {
                    process_ids: vec![ProcessId::new("cmd-1").unwrap()],
                    wait_ms: 0,
                },
                Duration::ZERO,
            )
            .await
            .expect_err("no answer");
        assert_eq!(name(&machine.lease(&connections).await), "dial-2");
        assert!(!other.client().is_closed());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn forgetting_a_machine_ends_its_connections_at_once() {
        let connections = EnvironmentConnections::default();
        let machine = FakeMachine::new(1);
        let (first, second) = (
            machine.lease(&connections).await,
            machine.lease(&connections).await,
        );
        let other = connections
            .lease("another", None, DialPower::Wake, || machine.dial())
            .await
            .unwrap();

        connections.forget("machine");
        settle().await;

        assert!(first.client().is_closed() && second.client().is_closed());
        assert!(!other.client().is_closed());
        assert_eq!(name(&machine.lease(&connections).await), "dial-4");
        connections.forget("never used");
    }

    /// What is known about the power of a machine can be minutes old. The calls that
    /// woke it must not end each other's connections for that long.
    #[tokio::test(flavor = "current_thread")]
    async fn only_connections_from_before_a_machine_slept_are_dialed_again() {
        let connections = EnvironmentConnections::default();
        let machine = FakeMachine::new(16);
        let now = super::super::lifecycle::clock_ms();
        let before = machine.lease(&connections).await;
        let seen_asleep_at = |at_ms: i64| {
            let (connections, machine) = (&connections, &machine);
            async move {
                connections
                    .lease("machine", Some(at_ms), DialPower::Wake, || machine.dial())
                    .await
                    .unwrap()
            }
        };

        let awake = seen_asleep_at(now - 1_000).await;
        assert_eq!(name(&awake), "dial-1");

        let woken = seen_asleep_at(now + 60_000).await;
        settle().await;
        assert_eq!(name(&woken), "dial-2");
        assert!(before.client().is_closed());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_caller_that_gives_up_leaves_the_dial_to_the_next_one() {
        let connections = EnvironmentConnections::default();
        let machine = FakeMachine::new(16);
        {
            let stuck = connections.lease("machine", None, DialPower::Wake, std::future::pending);
            assert!(stuck.now_or_never().is_none());
        }
        assert_eq!(name(&machine.lease(&connections).await), "dial-1");
    }
}
