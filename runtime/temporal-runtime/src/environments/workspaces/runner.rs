//! Gives each machine with connected workspaces to one process of the
//! environment-gateway role.
//!
//! A lease in the database says which one. It is renewed while the process lives, and
//! another process takes over soon after it doesn't. A process that cannot renew its
//! leases in time stops its syncs before they run out; one that was paused for longer
//! is refused by the database, see [`EnvironmentWorkspaceStore::commit_sync`].
//!
//! [`EnvironmentWorkspaceStore::commit_sync`]: environments::EnvironmentWorkspaceStore::commit_sync

use std::{collections::HashMap, sync::Arc, time::Duration};

use async_trait::async_trait;
use environment_client::{ClientError, DataClient};
use environments::{EnvironmentId, EnvironmentRecord};
use futures_util::{StreamExt as _, stream};
use store_pg::{
    PgStore, UnsyncedMachine,
    changes::{ChangeKind, gather, next_change_of},
};
use tokio::{task::JoinSet, time::Instant};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::machine::{Absence, MachineRoute, MachineSync, MachineTiming, SyncCapacity};
use crate::{
    environments::{
        gateway::EnvironmentGatewayClientConfig,
        resolver::{EnvironmentResolver, route_refusal_error},
    },
    universe::UniverseRuntime,
};

const LEASE: Duration = Duration::from_secs(15);
const RENEW: Duration = Duration::from_secs(4);
const DATABASE_TIMEOUT: Duration = Duration::from_secs(4);
/// Syncs stop this long before their lease runs out.
const MARGIN: Duration = Duration::from_secs(3);
/// Most machines that one look takes. The next one takes more.
const MACHINES_PER_LOOK: u32 = 200;
const LEASES_AT_ONCE: usize = 8;

const CLIENT: &str = "lightspeed-workspace-sync";
/// How long a machine may take for an answer without a deadline of its own.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

/// One stretch of time that this process has had the lease of a machine.
struct Running {
    turn: u64,
    cancel: CancellationToken,
}

struct Ended {
    machine: UnsyncedMachine,
    turn: u64,
}

/// Runs for as long as the process has the role.
pub async fn run_workspace_syncs(universes: Arc<UniverseRuntime>) {
    let owner = Uuid::new_v4();
    let pool = universes.stores().pool().clone();
    let mut changes = universes.stores().changes().subscribe_all();
    let mut renewal = tokio::time::interval(RENEW);
    renewal.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let capacity = SyncCapacity::default();
    let mut running: HashMap<UnsyncedMachine, Running> = HashMap::new();
    let mut turns = 0;
    let mut machines: JoinSet<Ended> = JoinSet::new();
    // When the leases run out, as far as this process can be sure.
    let mut leased_until = Instant::now() + LEASE;
    loop {
        let mut renew = false;
        tokio::select! {
            _ = renewal.tick() => renew = true,
            // A lease that is released is found with the next renewal.
            () = next_change_of(ChangeKind::Environment, &mut changes) => gather(&mut changes).await,
            Some(ended) = machines.join_next() => {
                match ended {
                    Ok(Ended { machine, turn }) => {
                        // It may have lost the lease and got it again meanwhile.
                        if running.get(&machine).is_some_and(|running| running.turn == turn) {
                            running.remove(&machine);
                            release(&pool, &machine, owner).await;
                        }
                    }
                    Err(error) if error.is_cancelled() => {}
                    Err(error) => {
                        // Nobody knows which machine it was, so all start again.
                        tracing::error!(%error, "syncing a machine ended unexpectedly");
                        stop_all(&mut running, &mut machines).await;
                    }
                }
                continue;
            }
        }
        if renew {
            let asked = Instant::now();
            let renewed = tokio::time::timeout(
                DATABASE_TIMEOUT,
                store_pg::renew_sync_leases(&pool, owner, LEASE),
            )
            .await;
            match renewed {
                Ok(Ok(held)) => {
                    leased_until = asked + LEASE;
                    running.retain(|machine, running| {
                        let holds = held.contains(machine);
                        if !holds {
                            tracing::warn!(environment_id = %machine.environment_id, "lost the lease to sync this machine");
                            running.cancel.cancel();
                        }
                        holds
                    });
                    // Left over from something that failed halfway.
                    for machine in held {
                        if !running.contains_key(&machine) {
                            release(&pool, &machine, owner).await;
                        }
                    }
                }
                Ok(Err(error)) => tracing::warn!(%error, "could not renew the sync leases"),
                Err(_) => tracing::warn!("renewing the sync leases timed out"),
            }
            if !running.is_empty() && Instant::now() + MARGIN >= leased_until {
                tracing::warn!("stopping all workspace syncs, because their leases run out");
                stop_all(&mut running, &mut machines).await;
                continue;
            }
        }
        let free = tokio::time::timeout(
            DATABASE_TIMEOUT,
            store_pg::list_unsynced_machines(&pool, MACHINES_PER_LOOK),
        )
        .await;
        let free = match free {
            Ok(Ok(free)) => free,
            Ok(Err(error)) => {
                tracing::warn!(%error, "could not look for machines to sync");
                continue;
            }
            Err(_) => continue,
        };
        if running.is_empty() {
            leased_until = Instant::now() + LEASE;
        }
        let mut taken = Vec::new();
        let taking = stream::iter(free)
            .map(|machine| {
                let pool = &pool;
                async move {
                    let taken = store_pg::acquire_sync_lease(pool, &machine, owner, LEASE).await;
                    matches!(taken, Ok(true)).then_some(machine)
                }
            })
            .buffer_unordered(LEASES_AT_ONCE)
            .for_each(|machine| {
                taken.extend(machine);
                std::future::ready(())
            });
        // The renewal must not wait for a slow database. What was taken and is not in
        // the list is released there.
        let _ = tokio::time::timeout(DATABASE_TIMEOUT, taking).await;
        for machine in taken {
            // It ran here already, and its lease ran out: the old one ends by itself.
            if running.contains_key(&machine) {
                continue;
            }
            let cancel = CancellationToken::new();
            turns += 1;
            let turn = turns;
            running.insert(
                machine.clone(),
                Running {
                    turn,
                    cancel: cancel.clone(),
                },
            );
            let sync = machine_sync(&universes, &machine, owner, capacity.clone());
            machines.spawn(async move {
                sync.run(cancel).await;
                Ended { machine, turn }
            });
        }
    }
}

async fn release(pool: &sqlx::PgPool, machine: &UnsyncedMachine, owner: Uuid) {
    let released = tokio::time::timeout(
        DATABASE_TIMEOUT,
        store_pg::release_sync_lease(pool, machine, owner),
    )
    .await;
    if !matches!(released, Ok(Ok(()))) {
        tracing::debug!(environment_id = %machine.environment_id, "could not release a sync lease");
    }
}

async fn stop_all(running: &mut HashMap<UnsyncedMachine, Running>, machines: &mut JoinSet<Ended>) {
    running.clear();
    machines.shutdown().await;
}

fn machine_sync(
    universes: &UniverseRuntime,
    machine: &UnsyncedMachine,
    owner: Uuid,
    capacity: SyncCapacity,
) -> MachineSync {
    let store: Arc<PgStore> = universes.stores().store_for(machine.universe_id);
    MachineSync {
        universe_id: machine.universe_id,
        environment_id: machine.environment_id.clone(),
        owner,
        connections: store.clone(),
        blobs: store.clone(),
        blob_graph: Some(store.clone()),
        workspaces: store.clone(),
        changes: store.changes().clone(),
        route: Arc::new(GatewayRoute {
            environment_id: machine.environment_id.clone(),
            resolver: EnvironmentResolver::from_pg_store(store),
            gateway: universes.environment_gateway().clone(),
        }),
        capacity,
        timing: MachineTiming::default(),
    }
}

/// The machine over the worker route, which asks the provider whether it is awake.
struct GatewayRoute {
    environment_id: EnvironmentId,
    resolver: EnvironmentResolver,
    gateway: EnvironmentGatewayClientConfig,
}

fn presence_of(record: &EnvironmentRecord) -> String {
    format!(
        "{} {} {:?}",
        record.state.as_str(),
        record.display_status().as_str(),
        record
            .registered()
            .map(|source| (source.connected, source.connection_changed_at_ms)),
    )
}

#[async_trait]
impl MachineRoute for GatewayRoute {
    async fn presence(&self) -> String {
        match self.resolver.read(&self.environment_id).await {
            Ok(record) => presence_of(&record),
            Err(_) => String::new(),
        }
    }

    async fn dial(&self) -> Result<DataClient, Absence> {
        let now = crate::environments::lifecycle::clock_ms();
        let record = self
            .resolver
            .resolve_for_connection(&self.environment_id, now)
            .await
            .map_err(|error| Absence::Waiting(error.to_string()))?;
        let endpoint = self
            .gateway
            .endpoint_for(self.resolver.universe_id(), &record);
        let options = self
            .gateway
            .no_wake_connect_options(CLIENT)
            .with_request_timeout(REQUEST_TIMEOUT);
        match DataClient::connect_initialized(&endpoint, options).await {
            Ok((client, _)) => Ok(client),
            Err(ClientError::UpgradeRejected { status: 412, .. }) => Err(Absence::Waiting(
                "the machine is asleep; its folders catch up when it is used".to_owned(),
            )),
            Err(error @ ClientError::VersionMismatch { .. }) => {
                Err(Absence::Unusable(error.to_string()))
            }
            Err(error) => Err(Absence::Waiting(
                match route_refusal_error(&record, &error) {
                    Some(refusal) => refusal.to_string(),
                    None => {
                        tracing::debug!(environment_id = %self.environment_id, %error, "could not reach a machine to sync its folders");
                        "the machine cannot be reached".to_owned()
                    }
                },
            )),
        }
    }
}
