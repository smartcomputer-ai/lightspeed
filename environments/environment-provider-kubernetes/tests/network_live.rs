//! Restricted machines on an installed operator, in a cluster that enforces
//! network policies.
//!
//! The operator needs `networkPolicies.enforced`, and `workloadEgress` rules
//! that allow the two servers in `LIGHTSPEED_KUBERNETES_NETWORK_SERVERS`
//! (`10.1.0.1:8080 10.1.0.2:8080`) and name lookups.
//! `LIGHTSPEED_KUBERNETES_NETWORK_NAME` is a name of the first server. The
//! template's image has bash, and `network-probe.sh` as its entrypoint, with
//! the same servers in `NETWORK_SERVERS`.
use std::time::{Duration, Instant};

use anyhow::{Context, ensure};
use environment_client::{ConnectOptions, ControllerClient, DataClient};
use environment_protocol::{
    control::{
        network::{DestinationState, NetworkObservation, SetTargetNetworkParams, TargetNetwork},
        target::{
            CloseTargetParams, CreateTargetParams, GetTargetParams, TargetOwner, TargetPhase,
            TargetRef,
        },
    },
    data::exec::{ExecState, ExitStatus},
    ids::TemplateId,
    routes::{DataRouteBase, provider_data_route},
};
use serde_json::json;
use tokio::time::{sleep, timeout};

mod live;
use live::{connection, dial, owner};

const PATIENCE: Duration = Duration::from_secs(60);

fn network(revision: u64, servers: &[&str]) -> anyhow::Result<TargetNetwork> {
    let destinations = servers
        .iter()
        .enumerate()
        .map(|(index, server)| {
            let (host, port) = server.rsplit_once(':').context("expected host:port")?;
            let port: u16 = port.parse()?;
            Ok(json!({"name": format!("server-{index}"), "host": host, "ports": [port]}))
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    Ok(serde_json::from_value(json!({
        "revision": revision, "access": "restricted", "destinations": destinations,
    }))?)
}

struct Machine<'a> {
    controller: &'a ControllerClient,
    owner: TargetOwner,
    data: DataClient,
}

impl<'a> Machine<'a> {
    async fn create(
        controller: &'a ControllerClient,
        endpoint: &str,
        options: &ConnectOptions,
        owner: TargetOwner,
        servers: &[&str],
    ) -> anyhow::Result<Self> {
        let target = controller
            .create_target(&CreateTargetParams {
                owner: owner.clone(),
                template_id: TemplateId::new(std::env::var("LIGHTSPEED_KUBERNETES_TEMPLATE_ID")?)?,
                display_name: None,
                idle: None,
                network: Some(network(1, servers)?),
            })
            .await?
            .target;
        let base = DataRouteBase::derived_from_controller(endpoint)?;
        let id = target.target_id.context("missing target id")?;
        let route = provider_data_route(&base, &owner, &id);
        let data = timeout(PATIENCE, dial(&route, options)).await??;
        Ok(Self {
            controller,
            owner,
            data,
        })
    }

    fn target(&self) -> TargetRef {
        TargetRef {
            owner: self.owner.clone(),
            target_id: None,
        }
    }

    async fn run(&self, script: &str) -> anyhow::Result<(Option<ExitStatus>, String)> {
        let id = format!("network-{}", uuid::Uuid::new_v4().simple());
        self.data
            .start_process(&serde_json::from_value(json!({
                "processId": id,
                "command": {"argv": ["/bin/bash", "-c", script], "timeoutMs": 30_000},
            }))?)
            .await?;
        let mut output = String::new();
        loop {
            let page = self
                .data
                .read_process(&serde_json::from_value(json!({
                    "processId": id, "maxBytes": 65536, "waitMs": 5000, "returnOn": "exit",
                }))?)
                .await?;
            for chunk in &page.output.chunks {
                output.push_str(&String::from_utf8_lossy(chunk.data.as_slice()));
            }
            if page.state == ExecState::Exited && page.output.next == page.output.end {
                return Ok((page.exit, output));
            }
        }
    }

    async fn connects(&self, server: &str) -> anyhow::Result<bool> {
        let address = server.replacen(':', "/", 1);
        let script = format!("timeout 2 bash -c 'exec 3<>/dev/tcp/{address}'");
        Ok(self.run(&script).await?.0 == Some(ExitStatus::Code { code: 0 }))
    }

    async fn until(&self, server: &str, open: bool) -> anyhow::Result<Duration> {
        let start = Instant::now();
        while self.connects(server).await? != open {
            ensure!(start.elapsed() < PATIENCE, "{server}: expected open={open}");
            sleep(Duration::from_millis(200)).await;
        }
        Ok(start.elapsed())
    }

    async fn restrict(&self, revision: u64, servers: &[&str]) -> anyhow::Result<()> {
        let params = SetTargetNetworkParams {
            target: self.target(),
            network: network(revision, servers)?,
        };
        self.controller.set_target_network(&params).await?;
        self.settled(revision).await?;
        Ok(())
    }

    async fn settled(&self, revision: u64) -> anyhow::Result<NetworkObservation> {
        let start = Instant::now();
        loop {
            let get = GetTargetParams {
                target: self.target(),
            };
            let observed = self.controller.get_target(&get).await?.target;
            let network = observed.network.context("no network reported")?;
            let mut states = network.destinations.iter().map(|d| d.state);
            if network.revision == revision
                && states.all(|state| state != DestinationState::Pending)
            {
                return Ok(network);
            }
            ensure!(start.elapsed() < PATIENCE, "still pending: {network:?}");
            sleep(Duration::from_millis(200)).await;
        }
    }
}

async fn close(controller: &ControllerClient, owner: &TargetOwner) -> anyhow::Result<()> {
    let target = TargetRef {
        owner: owner.clone(),
        target_id: None,
    };
    let close = CloseTargetParams { target };
    timeout(PATIENCE, async {
        while controller.close_target(&close).await?.target.phase != TargetPhase::Closed {
            sleep(Duration::from_secs(1)).await;
        }
        Ok(())
    })
    .await?
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires a Kubernetes provider with networkPolicies.enforced and two servers"]
async fn restricted_machines_reach_only_their_own_destinations() -> anyhow::Result<()> {
    let (endpoint, options) = connection().await?;
    let servers = std::env::var("LIGHTSPEED_KUBERNETES_NETWORK_SERVERS")?;
    let (first, second) = servers.split_once(' ').context("expected two servers")?;
    let (controller, _) = ControllerClient::connect_initialized(&endpoint, options.clone()).await?;
    let owners = [owner(), owner()];
    let exercise = async {
        let [one, two] = [[first], [second]];
        let [left, right] = owners.clone();
        let (a, b) = tokio::try_join!(
            Machine::create(&controller, &endpoint, &options, left, &one),
            Machine::create(&controller, &endpoint, &options, right, &two),
        )?;
        // From its first moment, a machine reaches its own server only.
        sleep(Duration::from_secs(15)).await;
        for (machine, own, other) in [(&a, first, second), (&b, second, first)] {
            let (_, log) = machine.run("cat /workspace/first-connections").await?;
            let outcomes = |server: &str, outcome: &str| {
                let line = format!(" {server} {outcome}");
                log.lines().filter(|l| l.ends_with(&line)).count()
            };
            ensure!(outcomes(own, "open") > 0, "never reached {own}:\n{log}");
            ensure!(outcomes(other, "closed") > 0, "did not try {other}:\n{log}");
            ensure!(outcomes(other, "open") == 0, "reached {other}:\n{log}");
            ensure!(machine.connects(own).await? && !machine.connects(other).await?);
            let network = machine.settled(1).await?;
            ensure!(network.destinations[0].state == DestinationState::Active);
        }

        // Another destination works without a restart, and only on this one.
        a.restrict(2, &[first, second]).await?;
        println!("opened after {:?}", a.until(second, true).await?);
        ensure!(a.connects(first).await? && !b.connects(first).await?);
        a.restrict(3, &[second]).await?;
        println!("closed after {:?}", a.until(first, false).await?);
        ensure!(a.connects(second).await? && b.connects(second).await?);
        // The same daemon answers all along.
        a.data.close().await?;
        b.data.close().await?;
        Ok(())
    };
    let result = timeout(Duration::from_secs(240), exercise).await;
    for owner in &owners {
        close(&controller, owner).await?;
    }
    result?
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires a Kubernetes provider with networkPolicies.enforced and a name of a server"]
async fn a_name_opens_its_addresses() -> anyhow::Result<()> {
    let (endpoint, options) = connection().await?;
    let name = std::env::var("LIGHTSPEED_KUBERNETES_NETWORK_NAME")?;
    let servers = std::env::var("LIGHTSPEED_KUBERNETES_NETWORK_SERVERS")?;
    let (_, port) = name.rsplit_once(':').context("expected name:port")?;
    let other = servers.split(' ').nth(1).context("expected two servers")?;
    let missing = format!("missing.example.invalid:{port}");
    let (controller, _) = ControllerClient::connect_initialized(&endpoint, options.clone()).await?;
    let owner = owner();
    let exercise = async {
        let machine = Machine::create(
            &controller,
            &endpoint,
            &options,
            owner.clone(),
            &[&name, &missing],
        )
        .await?;
        let network = machine.settled(1).await?;
        let states: Vec<_> = network.destinations.iter().map(|d| d.state).collect();
        ensure!(
            states == [DestinationState::Active, DestinationState::Blocked],
            "{network:?}"
        );
        machine.until(&name, true).await?;
        ensure!(!machine.connects(other).await?);
        machine.data.close().await?;
        Ok(())
    };
    let result = timeout(Duration::from_secs(120), exercise).await;
    close(&controller, &owner).await?;
    result?
}
