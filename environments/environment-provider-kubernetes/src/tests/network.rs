//! The network of a machine, from the controller to its NetworkPolicy.
use std::{collections::HashMap, net::IpAddr};

use environment_protocol::{
    control::{
        handshake::ControllerCapabilities,
        network::{DestinationState, NetworkAccess, SetTargetNetworkParams, TargetNetwork},
        target::TargetObservation,
        template::ListTemplatesParams,
    },
    error::Capability,
    jsonrpc::{Id, Request},
};
use environment_provider::controller::{Controller, dispatch};
use tokio::time::{Duration, timeout};

use super::*;
use crate::{resource::name, server::KubernetesController};

#[derive(Clone, Default)]
struct Hosts(Arc<Mutex<HashMap<&'static str, Vec<IpAddr>>>>);

impl Hosts {
    fn set(&self, name: &'static str, addresses: &[&str]) {
        let addresses = addresses.iter().map(|a| a.parse().unwrap()).collect();
        self.0.lock().unwrap().insert(name, addresses);
    }
}

#[async_trait::async_trait]
impl Resolver for Hosts {
    async fn resolve(&self, name: &str) -> std::io::Result<Vec<IpAddr>> {
        let found = self.0.lock().unwrap().get(name).cloned();
        found.ok_or_else(|| std::io::ErrorKind::NotFound.into())
    }
}

fn enforced(mut config: Config) -> Config {
    config.network_policies.enforced = true;
    config.workload_egress = serde_json::from_value(json!([
        {"to": [{"ipBlock": {"cidr": "10.0.0.0/8"}}], "ports": [{"port": 443}, {"port": 5432}]},
        {"to": [{"podSelector": {}}], "ports": [{"port": 53, "protocol": "UDP"}]},
    ]))
    .unwrap();
    config
}

fn network(revision: u64, hosts: &[&str]) -> TargetNetwork {
    let destinations: Vec<_> = hosts
        .iter()
        .enumerate()
        .map(|(index, host)| json!({"name": format!("d{index}"), "host": host, "ports": [443]}))
        .collect();
    serde_json::from_value(
        json!({"revision": revision, "access": "restricted", "destinations": destinations}),
    )
    .unwrap()
}

fn restricted_request(hosts: &[&str]) -> CreateTargetParams {
    CreateTargetParams {
        network: Some(network(1, hosts)),
        ..request()
    }
}

fn change(network: TargetNetwork) -> SetTargetNetworkParams {
    SetTargetNetworkParams {
        target: target(),
        network,
    }
}

fn cidrs(cluster: &Cluster) -> Vec<String> {
    let store = cluster.lock().unwrap();
    let egress = store.policy.as_ref().unwrap()["spec"]["egress"].clone();
    egress
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|rule| rule["to"].as_array().unwrap().clone())
        .filter_map(|peer| Some(peer["ipBlock"]["cidr"].as_str()?.to_owned()))
        .collect()
}

fn states(observed: &TargetObservation) -> (u64, Vec<DestinationState>) {
    let network = observed.network.as_ref().unwrap();
    let states = network.destinations.iter().map(|d| d.state).collect();
    (network.revision, states)
}

fn assert_waiting_for_policy(observed: &TargetObservation) {
    assert_eq!(states(observed), (0, vec![]));
    assert_eq!(
        observed.network.as_ref().unwrap().access,
        NetworkAccess::Open
    );
    assert_eq!(
        observed.message.as_ref().unwrap().as_str(),
        "waiting for the network policy"
    );
}

async fn observe(backend: &Kubernetes) -> TargetObservation {
    let params = GetTargetParams { target: target() };
    backend.get(params).await.unwrap()
}

/// Deliver the state of the cluster and handle the key, as one event does.
async fn deliver(backend: &Kubernetes, cluster: &Cluster) {
    sync_cache(backend, cluster);
    let key = name(&request().owner);
    backend.reconcile_event(&key).await.unwrap();
}

#[tokio::test]
async fn a_restricted_machine_has_its_own_policy_before_its_first_program() {
    for config in [config(), persistent_config()] {
        let cluster = Cluster::default();
        let persistent = config.templates[0].workspace.is_some();
        let backend = provider(&cluster, enforced(config));
        let created = backend
            .create(restricted_request(&["10.1.0.1", "192.0.2.1"]))
            .await
            .unwrap();
        assert_waiting_for_policy(&created);

        // Nothing starts as long as the policy cannot be written.
        cluster.lock().unwrap().reject_policy = Some(StatusCode::FORBIDDEN);
        for _ in 0..3 {
            sync_cache(&backend, &cluster);
            let key = name(&request().owner);
            assert!(backend.reconcile_event(&key).await.is_err());
        }
        {
            let mut store = cluster.lock().unwrap();
            assert!(store.pod.is_none() && store.set.is_none() && store.launches == 0);
            store.reject_policy = None;
        }

        // The fake API refuses a Pod or StatefulSet without a policy.
        deliver(&backend, &cluster).await;
        deliver(&backend, &cluster).await;
        {
            let store = cluster.lock().unwrap();
            assert_eq!(store.set.is_some(), persistent);
            assert_eq!(store.pod.is_some(), !persistent);
            let policy = store.policy.as_ref().unwrap();
            assert_eq!(policy["metadata"]["name"], "ls-cr-uid");
            let owner = &policy["metadata"]["ownerReferences"][0];
            assert_eq!(owner["kind"], "LightspeedEnvironment");
            assert_eq!(owner["uid"], "cr-uid");
            assert_eq!(
                policy["spec"],
                json!({
                    "podSelector": {"matchLabels": {"environments.lightspeed.ai/target-id": "cr-uid"}},
                    "policyTypes": ["Egress"],
                    "egress": [{
                        "to": [{"ipBlock": {"cidr": "10.1.0.1/32"}}],
                        "ports": [{"protocol": "TCP", "port": 443}],
                    }],
                })
            );
            assert_eq!(store.policy_writes, 1);
        }
        let observed = observe(&backend).await;
        assert_eq!(
            states(&observed),
            (1, vec![DestinationState::Active, DestinationState::Blocked])
        );
        assert_eq!(observed.network.unwrap().access, NetworkAccess::Restricted);
    }
}

#[tokio::test]
async fn a_policy_that_is_changed_or_deleted_comes_back() {
    let cluster = Cluster::default();
    let backend = provider(&cluster, enforced(config()));
    backend
        .create(restricted_request(&["10.1.0.1"]))
        .await
        .unwrap();
    deliver(&backend, &cluster).await;
    let good = cluster.lock().unwrap().policy.clone();
    for damage in [
        |policy: &mut Option<Value>| *policy = None,
        |policy: &mut Option<Value>| policy.as_mut().unwrap()["spec"]["egress"] = json!([{}]),
        |policy: &mut Option<Value>| policy.as_mut().unwrap()["spec"]["podSelector"] = json!({}),
    ] {
        damage(&mut cluster.lock().unwrap().policy);
        assert_waiting_for_policy(&observe(&backend).await);
        deliver(&backend, &cluster).await;
        let store = cluster.lock().unwrap();
        let spec = |policy: &Option<Value>| policy.as_ref().unwrap()["spec"].clone();
        assert_eq!(spec(&store.policy), spec(&good));
    }
    damage_free_sweep(&backend, &cluster).await;
}

async fn damage_free_sweep(backend: &Kubernetes, cluster: &Cluster) {
    let writes = cluster.lock().unwrap().policy_writes;
    backend.sweep().await.unwrap();
    assert_eq!(cluster.lock().unwrap().policy_writes, writes);
    cluster.lock().unwrap().policy = None;
    backend.sweep().await.unwrap();
    assert_eq!(cluster.lock().unwrap().policy_writes, writes + 1);
}

#[tokio::test]
async fn a_change_applies_at_once_and_only_forward() {
    let cluster = Cluster::default();
    let backend = provider(&cluster, enforced(config()));
    backend
        .create(restricted_request(&["10.1.0.1"]))
        .await
        .unwrap();
    deliver(&backend, &cluster).await;
    let pod = cluster.lock().unwrap().pod.clone();

    let both = network(3, &["10.1.0.1", "10.2.0.0/16"]);
    for _ in 0..2 {
        let changed = backend.set_network(change(both.clone())).await.unwrap();
        assert_eq!(states(&changed), (3, vec![DestinationState::Active; 2]));
        assert_eq!(cidrs(&cluster), ["10.1.0.1/32", "10.2.0.0/16"]);
        assert_eq!(cluster.lock().unwrap().policy_writes, 2);
    }
    // Late and repeated requests change nothing.
    let old = backend.set_network(change(network(2, &[]))).await.unwrap();
    assert_eq!(states(&old).0, 3);
    assert_eq!(cidrs(&cluster).len(), 2);
    let conflict = backend
        .set_network(change(network(3, &["10.3.0.1"])))
        .await
        .unwrap_err();
    assert_eq!(conflict.kind(), ProtocolErrorKind::InvalidParams);

    let none = backend.set_network(change(network(4, &[]))).await.unwrap();
    assert_eq!(states(&none), (4, vec![]));
    assert!(cidrs(&cluster).is_empty());
    let mut open = network(5, &["10.1.0.1"]);
    open.access = NetworkAccess::Open;
    let opened = backend.set_network(change(open)).await.unwrap();
    assert_eq!(states(&opened), (5, vec![]));
    assert_eq!(cidrs(&cluster), ["10.0.0.0/8"]);
    assert_eq!(cluster.lock().unwrap().pod, pod);

    // It is stored first, so a failure is made up for later.
    cluster.lock().unwrap().reject_policy = Some(StatusCode::SERVICE_UNAVAILABLE);
    let late = backend
        .set_network(change(network(6, &["10.4.0.1"])))
        .await
        .unwrap();
    assert_waiting_for_policy(&late);
    cluster.lock().unwrap().reject_policy = None;
    let restarted = provider(&cluster, enforced(config()));
    deliver(&restarted, &cluster).await;
    assert_eq!(cidrs(&cluster), ["10.4.0.1/32"]);
    assert_eq!(
        states(&observe(&restarted).await),
        (6, vec![DestinationState::Active])
    );

    let missing = SetTargetNetworkParams {
        target: TargetRef {
            target_id: Some(ProviderTargetId::new("other").unwrap()),
            ..target()
        },
        network: network(7, &[]),
    };
    assert_eq!(
        backend.set_network(missing).await.unwrap_err().kind(),
        ProtocolErrorKind::NotFound
    );
}

#[tokio::test]
async fn removing_every_destination_waits_for_the_running_machines_policy() {
    for create in [request(), restricted_request(&["10.1.0.1"])] {
        let cluster = Cluster::default();
        let backend = provider(&cluster, enforced(config()));
        backend.create(create).await.unwrap();
        deliver(&backend, &cluster).await;
        cluster.lock().unwrap().pod.as_mut().unwrap()["status"] =
            json!({"phase": "Running", "podIP": "10.1.2.3"});
        let before = cidrs(&cluster);
        assert!(!before.is_empty());

        cluster.lock().unwrap().reject_policy = Some(StatusCode::FORBIDDEN);
        let deny_all = network(2, &[]);
        let changed = backend.set_network(change(deny_all.clone())).await.unwrap();
        for observed in [changed, observe(&backend).await] {
            assert_eq!(observed.phase, TargetPhase::Active);
            assert_waiting_for_policy(&observed);
        }
        assert_eq!(cidrs(&cluster), before);

        cluster.lock().unwrap().reject_policy = None;
        let applied = backend.set_network(change(deny_all)).await.unwrap();
        assert!(cidrs(&cluster).is_empty());
        for observed in [applied, observe(&backend).await] {
            assert_eq!(states(&observed), (2, vec![]));
            assert_eq!(observed.network.unwrap().access, NetworkAccess::Restricted);
        }
    }
}

#[tokio::test]
async fn names_are_followed_without_holding_up_anything() {
    let cluster = Cluster::default();
    let hosts = Hosts::default();
    let backend = provider(&cluster, enforced(config())).with_resolver(Arc::new(hosts.clone()));
    let created = backend
        .create(restricted_request(&["db.example.com", "10.1.0.1"]))
        .await
        .unwrap();
    assert_waiting_for_policy(&created);
    // The machine starts although nobody has answered for the name yet.
    deliver(&backend, &cluster).await;
    assert!(cluster.lock().unwrap().pod.is_some());
    assert_eq!(cidrs(&cluster), ["10.1.0.1/32"]);
    assert_eq!(
        states(&observe(&backend).await).1,
        [DestinationState::Pending, DestinationState::Active]
    );

    let refresh = async || {
        sync_cache(&backend, &cluster);
        while timeout(Duration::from_millis(20), backend.cache.next())
            .await
            .is_ok()
        {}
        let changed = backend.names.refresh("db.example.com").await;
        backend.name_refreshed("db.example.com", changed);
        let queued = timeout(Duration::from_millis(20), backend.cache.next()).await;
        assert_eq!(queued.is_ok(), changed);
        if changed {
            backend.reconcile_event(&queued.unwrap()).await.unwrap();
        }
        changed
    };
    assert!(refresh().await);
    let unknown = observe(&backend).await;
    assert_eq!(states(&unknown).1[0], DestinationState::Blocked);

    hosts.set("db.example.com", &["10.2.0.1"]);
    assert!(refresh().await);
    assert_eq!(cidrs(&cluster), ["10.2.0.1/32", "10.1.0.1/32"]);
    assert_eq!(
        states(&observe(&backend).await).1,
        [DestinationState::Active; 2]
    );
    let writes = cluster.lock().unwrap().policy_writes;
    assert!(!refresh().await);
    assert_eq!(cluster.lock().unwrap().policy_writes, writes);
    hosts.set("db.example.com", &["10.2.0.2"]);
    assert!(refresh().await);
    let all = ["10.2.0.1/32", "10.2.0.2/32", "10.1.0.1/32"];
    assert_eq!(cidrs(&cluster), all);

    // After a restart, the addresses stay although no name server answers.
    let restarted =
        provider(&cluster, enforced(config())).with_resolver(Arc::new(Hosts::default()));
    deliver(&restarted, &cluster).await;
    assert!(!restarted.names.refresh("db.example.com").await);
    deliver(&restarted, &cluster).await;
    assert_eq!(cidrs(&cluster), all);

    // A name that no machine uses any more is no longer looked up.
    backend.set_network(change(network(2, &[]))).await.unwrap();
    assert!(!refresh().await);
    let unused = timeout(Duration::from_millis(20), backend.names.due()).await;
    assert!(unused.is_err());
}

#[tokio::test]
async fn the_running_operator_looks_up_names_by_itself() {
    let cluster = Cluster::default();
    let hosts = Hosts::default();
    hosts.set("db.example.com", &["10.2.0.1"]);
    let backend = provider(&cluster, enforced(config())).with_resolver(Arc::new(hosts));
    backend
        .create(restricted_request(&["db.example.com"]))
        .await
        .unwrap();
    sync_cache(&backend, &cluster);
    let applied = async {
        while cluster.lock().unwrap().policy.is_none() || cidrs(&cluster) != ["10.2.0.1/32"] {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::select! {
        _ = backend.events() => panic!("worker stopped"),
        _ = backend.follow_names() => panic!("worker stopped"),
        result = timeout(Duration::from_secs(5), applied) => result.unwrap(),
    }
}

#[tokio::test]
async fn without_enforcement_every_machine_is_open_and_nothing_else_is_promised() {
    let cluster = Cluster::default();
    let mut unchecked = enforced(config());
    unchecked.network_policies.enforced = false;
    let backend = Arc::new(provider(&cluster, unchecked));
    let controller = KubernetesController(backend.clone());
    let capabilities = controller.capabilities();
    assert_eq!(capabilities, ControllerCapabilities::default());
    let universe_id = request().owner.universe_id;
    let listed = backend
        .list(ListTemplatesParams { universe_id })
        .await
        .unwrap();
    assert!(listed.templates[0].network.is_none());
    for (method, params) in [
        (
            "target/create",
            serde_json::to_value(restricted_request(&[])).unwrap(),
        ),
        (
            "target/setNetwork",
            serde_json::to_value(change(network(1, &[]))).unwrap(),
        ),
    ] {
        let request = Request::new(Id::Number(1), method, &params).unwrap();
        let refused = dispatch(&controller, &capabilities, &request).await;
        assert!(matches!(
            refused.unwrap_err().data,
            ErrorData::CapabilityUnavailable {
                capability: Capability::Network
            }
        ));
    }
    assert!(cluster.lock().unwrap().environment.is_none());

    backend.create(request()).await.unwrap();
    deliver(&backend, &cluster).await;
    assert_eq!(cidrs(&cluster), ["10.0.0.0/8"]);
    assert!(observe(&backend).await.network.is_none());
}

#[tokio::test]
async fn turning_enforcement_off_opens_no_restricted_machine() {
    let cluster = Cluster::default();
    let backend = provider(&cluster, enforced(config()));
    backend
        .create(restricted_request(&["10.1.0.1"]))
        .await
        .unwrap();
    deliver(&backend, &cluster).await;
    let mut unchecked = enforced(config());
    unchecked.network_policies.enforced = false;
    let restarted = provider(&cluster, unchecked);
    deliver(&restarted, &cluster).await;
    assert_eq!(cidrs(&cluster), ["10.1.0.1/32"]);
    assert!(observe(&restarted).await.network.is_none());
}

#[tokio::test]
async fn machines_from_before_the_upgrade_are_open_and_can_be_restricted() {
    for config in [config(), persistent_config()] {
        let cluster = Cluster::default();
        let persistent = config.templates[0].workspace.is_some();
        let backend = provider(&cluster, enforced(config));
        backend.create(request()).await.unwrap();
        for _ in 0..2 {
            deliver(&backend, &cluster).await;
        }
        if persistent {
            schedule(&mut cluster.lock().unwrap(), "replica", "10.1.1.1");
            deliver(&backend, &cluster).await;
        }
        // The version before wrote no policy.
        cluster.lock().unwrap().policy = None;
        deliver(&backend, &cluster).await;
        assert_eq!(cidrs(&cluster), ["10.0.0.0/8"]);
        let observed = observe(&backend).await;
        assert_eq!(states(&observed), (0, vec![]));
        assert_eq!(observed.network.unwrap().access, NetworkAccess::Open);
        let changed = backend
            .set_network(change(network(1, &["10.1.0.1"])))
            .await
            .unwrap();
        assert_eq!(states(&changed), (1, vec![DestinationState::Active]));
        assert_eq!(cidrs(&cluster), ["10.1.0.1/32"]);
        assert_eq!(cluster.lock().unwrap().launches, usize::from(!persistent));
    }
}

#[tokio::test]
async fn a_crd_that_drops_the_network_starts_no_machine() {
    let cluster = Cluster::default();
    cluster.lock().unwrap().old_crd = true;
    let backend = provider(&cluster, enforced(config()));
    let refused = backend.create(restricted_request(&[])).await.unwrap_err();
    assert_eq!(refused.kind(), ProtocolErrorKind::Unavailable);
    assert!(cluster.lock().unwrap().environment.is_none());
    backend.create(request()).await.unwrap();
    let refused = backend
        .set_network(change(network(1, &[])))
        .await
        .unwrap_err();
    assert_eq!(refused.kind(), ProtocolErrorKind::Unavailable);
}

#[tokio::test]
async fn templates_offer_names_once_enforcement_is_confirmed() {
    let backend = provider(&Cluster::default(), enforced(config()));
    let controller = KubernetesController(Arc::new(backend));
    assert!(controller.capabilities().network);
    let universe_id = request().owner.universe_id;
    let listed = controller
        .list_templates(ListTemplatesParams { universe_id })
        .await
        .unwrap();
    assert_eq!(
        serde_json::to_value(&listed.templates[0]).unwrap()["network"],
        "names"
    );
}
