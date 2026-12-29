//! Exercise the real kube-rs transport against a namespaced in-memory API.
//! Keep resources across backend instances to simulate process restarts.
use std::sync::{Arc, Mutex};

use crate::{config::Config, resource::LightspeedEnvironment, *};
use axum::{
    Json, Router,
    body::Bytes,
    extract::State,
    http::{Method, StatusCode, Uri},
    response::{IntoResponse, Response},
};
use environment_protocol::{
    control::target::{TargetOwner, TargetPhase},
    error::{ErrorData, PreconditionReason, ProtocolErrorKind},
    idle::IdlePolicy,
    ids::{EnvironmentId, ProviderTargetId, TemplateId, UniverseId},
};
use kube::{Client, CustomResourceExt};
use serde_json::{Value, json};

const CR: &str =
    "/apis/environments.lightspeed.ai/v1alpha1/namespaces/workloads/lightspeedenvironments";
const POD: &str = "/api/v1/namespaces/workloads/pods";
const PVC: &str = "/api/v1/namespaces/workloads/persistentvolumeclaims";
const SERVICE: &str = "/api/v1/namespaces/workloads/services";
const SET: &str = "/apis/apps/v1/namespaces/workloads/statefulsets";
const POLICY: &str = "/apis/networking.k8s.io/v1/namespaces/workloads/networkpolicies";
const NOW: &str = "2026-01-01T00:00:00Z";

#[derive(Default)]
pub(crate) struct Store {
    pub(crate) environment: Option<Value>,
    pub(crate) pod: Option<Value>,
    pub(crate) claim: Option<Value>,
    pub(crate) service: Option<Value>,
    pub(crate) set: Option<Value>,
    pub(crate) policy: Option<Value>,
    pub(crate) policy_writes: usize,
    pub(crate) reject_policy: Option<StatusCode>,
    /// The CRD of an earlier version, which knows no network.
    pub(crate) old_crd: bool,
    pub(crate) claims: usize,
    pub(crate) launches: usize,
    pub(crate) fail_status_once: bool,
    pub(crate) publication_patches: usize,
    pub(crate) conflict_once: bool,
    pub(crate) api_reads: usize,
    pub(crate) reject: Option<StatusCode>,
}
pub(crate) type Cluster = Arc<Mutex<Store>>;

fn error(status: StatusCode, reason: &str) -> Response {
    (status,Json(json!({"apiVersion":"v1","kind":"Status","status":"Failure","message":reason,"reason":reason,"code":status.as_u16()}))).into_response()
}

fn advance(object: &mut Value) {
    let version = object["metadata"]["resourceVersion"].as_str().unwrap();
    let next = version.parse::<u64>().unwrap() + 1;
    object["metadata"]["resourceVersion"] = json!(next.to_string());
}

async fn api(State(cluster): State<Cluster>, method: Method, uri: Uri, bytes: Bytes) -> Response {
    let path = uri.path();
    let mut store = cluster.lock().unwrap();
    let mut input: Value = serde_json::from_slice(&bytes).unwrap_or_default();
    if path.ends_with("/status") && store.fail_status_once {
        store.fail_status_once = false;
        return error(StatusCode::CONFLICT, "Conflict");
    }
    let is_pod = path.starts_with(POD);
    if method == Method::PATCH && input["metadata"]["annotations"].is_object() {
        store.publication_patches += 1;
        if std::mem::take(&mut store.conflict_once) {
            return error(StatusCode::CONFLICT, "Conflict");
        }
    }
    if method == Method::GET {
        store.api_reads += 1;
    }
    let base = [POD, CR, PVC, SERVICE, SET, POLICY]
        .into_iter()
        .find(|base| path.starts_with(base))
        .expect("unexpected Kubernetes API");
    assert!(path.starts_with(base));
    if base == CR && store.old_crd && input["spec"].is_object() {
        input["spec"].as_object_mut().unwrap().remove("network");
    }
    if base == POLICY && method == Method::PATCH {
        if let Some(code) = store.reject_policy {
            return error(code, "private denial details");
        }
        // A server-side apply creates or replaces what this manager set.
        let query = uri.query().unwrap();
        assert!(query.contains("force=true") && query.contains(crate::resource::MANAGER));
        assert_eq!(
            path,
            format!("{base}/{}", input["metadata"]["name"].as_str().unwrap())
        );
        store.policy_writes += 1;
        input["metadata"]["uid"] = json!("policy-uid");
        input["metadata"]["resourceVersion"] = json!(store.policy_writes.to_string());
        if input["spec"]["egress"] == json!([]) {
            input["spec"].as_object_mut().unwrap().remove("egress");
        }
        store.policy = Some(input.clone());
        return Json(input).into_response();
    }
    if method == Method::POST && (is_pod || base == SET) {
        // Whatever starts a program comes after its rules.
        let policy = store.policy.as_ref().expect("the policy comes first");
        assert_eq!(
            policy["spec"]["podSelector"]["matchLabels"][crate::resource::TARGET_ID],
            store.environment.as_ref().unwrap()["metadata"]["uid"]
        );
    }
    if method == Method::POST && is_pod {
        store.launches += 1;
        if let Some(code) = store.reject {
            return error(code, "private denial details");
        }
    }
    if method == Method::POST && base == PVC {
        store.claims += 1;
    }
    if method == Method::POST && base == SET {
        assert_eq!(
            store.environment.as_ref().unwrap()["status"]["pvcUid"],
            "pvc-uid"
        );
    }
    let (slot, uid) = match base {
        POD => (&mut store.pod, "pod-uid"),
        PVC => (&mut store.claim, "pvc-uid"),
        SERVICE => (&mut store.service, "service-uid"),
        SET => (&mut store.set, "set-uid"),
        POLICY => (&mut store.policy, "policy-uid"),
        CR => (&mut store.environment, "cr-uid"),
        _ => unreachable!(),
    };
    if path == base {
        if method == Method::GET {
            return Json(json!({"metadata":{},"items":slot.iter().collect::<Vec<_>>()}))
                .into_response();
        }
        assert_eq!(method, Method::POST);
        assert!(slot.is_none());
        let mut object = input;
        object["metadata"]["uid"] = json!(uid);
        object["metadata"]["resourceVersion"] = json!("1");
        if uri
            .query()
            .is_some_and(|query| query.contains("dryRun=All"))
        {
            return Json(object).into_response();
        }
        *slot = Some(object.clone());
        return Json(object).into_response();
    }
    let Some(object) = slot.as_mut().filter(|o| {
        path.trim_end_matches("/status")
            == format!("{base}/{}", o["metadata"]["name"].as_str().unwrap())
    }) else {
        return error(StatusCode::NOT_FOUND, "NotFound");
    };
    match method {
        Method::GET => {}
        Method::DELETE => {
            assert_eq!(input["preconditions"]["uid"], object["metadata"]["uid"]);
            if object["metadata"]["finalizers"].is_null() {
                return Json(slot.take().unwrap()).into_response();
            }
            object["metadata"]["deletionTimestamp"] = json!(NOW);
        }
        Method::PATCH => {
            assert_eq!(input["metadata"]["uid"], object["metadata"]["uid"]);
            assert_eq!(
                input["metadata"]["resourceVersion"],
                object["metadata"]["resourceVersion"]
            );
            if path.ends_with("/status") {
                object["status"] = input["status"].clone();
            } else if input["spec"].is_object() {
                if let Some(network) = input["spec"].get("network") {
                    object["spec"]["network"] = network.clone();
                }
                advance(object);
            } else if let Some(changes) = input["metadata"]["annotations"].as_object() {
                for (key, value) in changes {
                    if value.is_null() {
                        object["metadata"]["annotations"]
                            .as_object_mut()
                            .unwrap()
                            .remove(key);
                    } else {
                        object["metadata"]["annotations"][key] = value.clone();
                    }
                }
                advance(object);
            } else {
                assert!(object["metadata"]["deletionTimestamp"].is_string());
                assert_eq!(input["metadata"]["finalizers"], json!([]));
                return Json(slot.take().unwrap()).into_response();
            }
        }
        _ => panic!("unexpected method {method}"),
    }
    Json(object.clone()).into_response()
}

pub(crate) fn config() -> Config {
    serde_json::from_value(json!({
        "listen":"0.0.0.0:8080","namespace":"workloads","credentialFile":"/secret",
        "templates":[{"templateId":"small","displayName":"Small","image":format!("registry/agent@sha256:{}","a".repeat(64)),
        "cpu":"500m","memory":"512Mi","ephemeralStorage":"4Gi"}]
    })).unwrap()
}

pub(crate) fn provider(cluster: &Cluster, config: Config) -> Kubernetes {
    let service = Router::new().fallback(api).with_state(cluster.clone());
    Kubernetes::new(
        Client::new(service, "workloads"),
        config,
        "provider-key".into(),
    )
    .unwrap()
}

// Deliver the current fake API contents as one complete watch snapshot.
// A mutation in the fake store alone must never alter a routing decision.
pub(crate) fn sync_cache(backend: &Kubernetes, cluster: &Cluster) {
    fn objects<T: serde::de::DeserializeOwned>(object: &Option<Value>) -> Vec<T> {
        object
            .iter()
            .map(|value| serde_json::from_value(value.clone()).unwrap())
            .collect()
    }
    let store = cluster.lock().unwrap();
    backend.cache.seed(
        objects(&store.environment),
        objects(&store.pod),
        objects(&store.claim),
        objects(&store.service),
        objects(&store.set),
        objects(&store.policy),
    );
}

pub(crate) fn request() -> CreateTargetParams {
    CreateTargetParams {
        owner: TargetOwner {
            universe_id: UniverseId::new("one").unwrap(),
            environment_id: EnvironmentId::new("a:1").unwrap(),
        },
        template_id: TemplateId::new("small").unwrap(),
        display_name: None,
        idle: None,
        network: None,
    }
}
pub(crate) fn target() -> TargetRef {
    TargetRef {
        owner: request().owner,
        target_id: Some(ProviderTargetId::new("cr-uid").unwrap()),
    }
}

#[test]
fn crd_matches_export_and_only_the_network_can_change() {
    let crd = LightspeedEnvironment::crd();
    assert_eq!(
        include_str!(
            "../../charts/lightspeed-kubernetes-operator/crds/lightspeedenvironments.yaml"
        ),
        serde_yaml::to_string(&crd).unwrap()
    );
    let json = serde_json::to_value(crd).unwrap();
    assert_eq!(
        json["spec"]["versions"][0]["schema"]["openAPIV3Schema"]["properties"]["spec"]["x-kubernetes-validations"]
            [0]["rule"],
        "self.universeId == oldSelf.universeId && self.environmentId == oldSelf.environmentId && self.template == oldSelf.template"
    );
}

#[tokio::test]
async fn catalog_and_credentials_are_strict() {
    let mut c = config();
    let description = c.templates[0].describe().unwrap();
    assert!(
        description.power_states.is_empty()
            && !description.public_ingress
            && description.idle.is_none()
    );
    let resources = description.resources.unwrap();
    assert_eq!(resources.memory_bytes, Some(512 << 20));
    assert_eq!(resources.disk_bytes, Some(4 << 30));
    assert_eq!(resources.vcpus, None);
    c.templates.push(c.templates[0].clone());
    assert!(c.validate().is_err());
    c.templates.pop();
    c.templates[0].image = "busybox:latest".into();
    assert!(c.validate().is_err());
    let f = tempfile::NamedTempFile::new().unwrap();
    c.credential_file = f.path().to_owned();
    for token in ["", "\n", "spaces here", "one\ntwo"] {
        tokio::fs::write(f.path(), token).await.unwrap();
        assert!(c.credential().await.is_err());
    }
    tokio::fs::write(f.path(), "token\n").await.unwrap();
    assert_eq!(c.credential().await.unwrap(), "token");
}

#[tokio::test]
async fn retries_use_the_original_snapshot_and_adopt_the_pod_after_a_status_conflict() {
    let cluster = Cluster::default();
    let backend = provider(&cluster, config());
    let mut idle = request();
    idle.idle = Some(IdlePolicy {
        close_after_ms: Some(5000),
        ..Default::default()
    });
    assert_eq!(
        backend.create(idle).await.unwrap_err().kind(),
        ProtocolErrorKind::InvalidParams
    );
    let created = backend.create(request()).await.unwrap();
    assert_eq!(created.target_id, target().target_id);
    assert_eq!(created.phase, TargetPhase::Provisioning);
    let mut changed = config();
    changed.templates[0].template_id = "new".into();
    changed.templates[0].image = format!("other@sha256:{}", "b".repeat(64));
    let restarted = provider(&cluster, changed);
    assert_eq!(restarted.create(request()).await.unwrap(), created);
    cluster.lock().unwrap().fail_status_once = true;
    restarted.sweep().await.unwrap();
    {
        let store = cluster.lock().unwrap();
        assert!(store.environment.as_ref().unwrap()["status"].is_null());
        let pod = store.pod.as_ref().unwrap();
        assert_eq!(pod["metadata"]["ownerReferences"][0]["uid"], "cr-uid");
        let spec = &pod["spec"];
        assert_eq!(spec["restartPolicy"], "Never");
        assert_eq!(spec["automountServiceAccountToken"], false);
        assert_eq!(spec["securityContext"]["runAsNonRoot"], true);
        let container = &spec["containers"][0];
        assert_eq!(container["image"], config().templates[0].image);
        assert_eq!(container["securityContext"]["readOnlyRootFilesystem"], true);
        assert_eq!(
            container["securityContext"]["capabilities"]["drop"],
            json!(["ALL"])
        );
    }
    let backend = provider(&cluster, config());
    backend.sweep().await.unwrap();
    assert_eq!(cluster.lock().unwrap().launches, 1);
    sync_cache(&backend, &cluster);
    assert_eq!(
        backend.route(target()).await,
        Err(DataRouteRefusal::Booting {})
    );
    for ip in ["127.0.0.1", "169.254.169.254", "8.8.8.8", "10.1.2.3"] {
        cluster.lock().unwrap().pod.as_mut().unwrap()["status"] =
            json!({"phase":"Running","podIP":ip});
        sync_cache(&backend, &cluster);
        let route = backend.route(target()).await;
        if ip == "10.1.2.3" {
            assert_eq!(route.unwrap(), "10.1.2.3:19091".parse().unwrap());
        } else {
            assert!(route.is_err())
        }
    }
    let mut foreign = target();
    foreign.owner.universe_id = UniverseId::new("other").unwrap();
    assert_eq!(
        backend.route(foreign.clone()).await,
        Err(DataRouteRefusal::Gone {})
    );
    let error = backend
        .close(CloseTargetParams { target: foreign })
        .await
        .unwrap_err();
    assert!(matches!(
        error.data,
        ErrorData::FailedPrecondition {
            reason: PreconditionReason::OwnerMismatch
        }
    ));
    cluster.lock().unwrap().pod = None;
    backend.sweep().await.unwrap();
    let restarted = provider(&cluster, config());
    restarted.sweep().await.unwrap();
    assert_eq!(
        restarted
            .get(GetTargetParams { target: target() })
            .await
            .unwrap()
            .phase,
        TargetPhase::Failed
    );
    assert_eq!(cluster.lock().unwrap().launches, 1);
}

#[tokio::test]
async fn close_by_owner_during_provisioning_survives_restart_at_every_step() {
    for launched in [false, true] {
        let cluster = Cluster::default();
        let backend = provider(&cluster, config());
        backend.create(request()).await.unwrap();
        if launched {
            backend.sweep().await.unwrap()
        }
        sync_cache(&backend, &cluster);
        let close = CloseTargetParams {
            target: TargetRef {
                owner: request().owner,
                target_id: None,
            },
        };
        assert_eq!(
            backend.close(close.clone()).await.unwrap().phase,
            TargetPhase::Closing
        );
        assert_eq!(
            backend.route(target()).await,
            Err(DataRouteRefusal::Gone {})
        );
        for _ in 0..4 {
            provider(&cluster, config()).sweep().await.unwrap();
        }
        assert_eq!(
            backend.close(close).await.unwrap().phase,
            TargetPhase::Closed
        );
        let store = cluster.lock().unwrap();
        assert_eq!(store.launches, usize::from(launched));
        assert!(store.environment.is_none() && store.pod.is_none());
    }
}

#[tokio::test]
async fn deletion_before_first_status_is_terminal_and_orphans_are_reaped() {
    for orphan in [true, false] {
        let cluster = Cluster::default();
        let backend = provider(&cluster, config());
        backend.create(request()).await.unwrap();
        cluster.lock().unwrap().fail_status_once = true;
        backend.sweep().await.unwrap();
        if orphan {
            cluster.lock().unwrap().environment = None;
        } else {
            cluster.lock().unwrap().pod.as_mut().unwrap()["metadata"]["deletionTimestamp"] =
                json!(NOW);
        }
        for _ in 0..3 {
            provider(&cluster, config()).sweep().await.unwrap();
        }
        let store = cluster.lock().unwrap();
        assert!(store.pod.is_none());
        assert_eq!(store.launches, 1);
        if !orphan {
            assert!(store.environment.as_ref().unwrap()["status"]["failure"].is_string())
        }
    }
}

#[tokio::test]
async fn stale_reference_cannot_close_a_new_target_or_route_to_a_replacement_pod() {
    let cluster = Cluster::default();
    let backend = provider(&cluster, config());
    let (a, b) = tokio::join!(backend.create(request()), backend.create(request()));
    assert_eq!(a.unwrap(), b.unwrap());
    let stale = TargetRef {
        target_id: Some(ProviderTargetId::new("old").unwrap()),
        ..target()
    };
    assert_eq!(
        backend
            .close(CloseTargetParams { target: stale })
            .await
            .unwrap()
            .phase,
        TargetPhase::Closed
    );
    backend.sweep().await.unwrap();
    {
        let mut store = cluster.lock().unwrap();
        let pod = store.pod.as_mut().unwrap();
        pod["metadata"]["uid"] = json!("replacement");
        pod["status"] = json!({"phase":"Running","podIP":"10.0.0.1"});
    }
    sync_cache(&backend, &cluster);
    assert!(matches!(
        backend.route(target()).await,
        Err(DataRouteRefusal::Failed { .. })
    ));
    backend.sweep().await.unwrap();
    assert_eq!(
        backend
            .get(GetTargetParams { target: target() })
            .await
            .unwrap()
            .phase,
        TargetPhase::Failed
    );
}

#[tokio::test]
async fn workload_pull_secrets_are_optional_and_state_uses_a_writable_subdirectory() {
    for secrets in [json!([]), json!([{"name":"registry.auth"}])] {
        let cluster = Cluster::default();
        let mut cfg = config();
        assert!(cfg.workload_image_pull_secrets.is_empty());
        cfg.workload_image_pull_secrets = serde_json::from_value(secrets.clone()).unwrap();
        let backend = provider(&cluster, cfg);
        backend.create(request()).await.unwrap();
        backend.sweep().await.unwrap();
        let store = cluster.lock().unwrap();
        let spec = &store.pod.as_ref().unwrap()["spec"];
        if secrets == json!([]) {
            assert!(spec["imagePullSecrets"].is_null())
        } else {
            assert_eq!(spec["imagePullSecrets"], secrets)
        }
        assert!(
            spec["containers"][0]["env"]
                .as_array()
                .unwrap()
                .contains(&json!({
                    "name":"LIGHTSPEED_ENVD_STATE_DIR","value":"/var/lib/lightspeed-envd/state"
                }))
        );
    }
    let mut cfg = config();
    cfg.workload_image_pull_secrets = serde_json::from_value(json!([{"name":"bad/name"}])).unwrap();
    assert!(cfg.validate().is_err());
}

#[tokio::test]
async fn pending_reasons_are_sanitized_and_startup_timeout_is_durable() {
    let cluster = Cluster::default();
    let backend = provider(&cluster, config());
    backend.create(request()).await.unwrap();
    backend.sweep().await.unwrap();
    let get = GetTargetParams { target: target() };
    for (status, reason) in [
        (
            json!({"phase":"Pending","conditions":[{"type":"PodScheduled","status":"False","reason":"Unschedulable","message":"private node details"}]}),
            "Unschedulable",
        ),
        (
            json!({"phase":"Pending","containerStatuses":[{"name":"envd","ready":false,"restartCount":0,"image":"private","imageID":"","state":{"waiting":{"reason":"ImagePullBackOff","message":"private registry details"}}}]}),
            "ImagePullBackOff",
        ),
    ] {
        cluster.lock().unwrap().pod.as_mut().unwrap()["status"] = status;
        let obs = backend.get(get.clone()).await.unwrap();
        assert_eq!(obs.phase, TargetPhase::Provisioning);
        let message = obs.message.unwrap();
        assert!(message.as_str().contains(reason));
        assert!(!message.as_str().contains("private"));
    }
    cluster.lock().unwrap().environment.as_mut().unwrap()["metadata"]["creationTimestamp"] =
        json!("2000-01-01T00:00:00Z");
    let obs = backend.get(get.clone()).await.unwrap();
    assert_eq!(obs.phase, TargetPhase::Failed);
    assert!(obs.message.unwrap().as_str().contains("25 minutes"));
    backend.sweep().await.unwrap();
    assert!(
        cluster.lock().unwrap().pod.as_ref().unwrap()["metadata"]["deletionTimestamp"].is_string()
    );
    let restarted = provider(&cluster, config());
    restarted.sweep().await.unwrap();
    restarted.sweep().await.unwrap();
    assert_eq!(restarted.get(get).await.unwrap().phase, TargetPhase::Failed);
    let store = cluster.lock().unwrap();
    assert!(store.pod.is_none());
    assert_eq!(store.launches, 1);
}

#[tokio::test]
async fn old_unlaunched_cr_cannot_start_after_restart() {
    let cluster = Cluster::default();
    let backend = provider(&cluster, config());
    backend.create(request()).await.unwrap();
    cluster.lock().unwrap().environment.as_mut().unwrap()["metadata"]["creationTimestamp"] =
        json!("2000-01-01T00:00:00Z");
    provider(&cluster, config()).sweep().await.unwrap();
    assert_eq!(cluster.lock().unwrap().launches, 0);
    assert_eq!(
        backend
            .get(GetTargetParams { target: target() })
            .await
            .unwrap()
            .phase,
        TargetPhase::Failed
    );
}

#[tokio::test]
async fn invalid_or_denied_pods_fail_once_but_service_errors_retry() {
    for code in [
        StatusCode::BAD_REQUEST,
        StatusCode::FORBIDDEN,
        StatusCode::UNPROCESSABLE_ENTITY,
        StatusCode::SERVICE_UNAVAILABLE,
    ] {
        let cluster = Cluster::default();
        cluster.lock().unwrap().reject = Some(code);
        let backend = provider(&cluster, config());
        backend.create(request()).await.unwrap();
        backend.sweep().await.unwrap();
        cluster.lock().unwrap().reject = None;
        provider(&cluster, config()).sweep().await.unwrap();
        let obs = backend
            .get(GetTargetParams { target: target() })
            .await
            .unwrap();
        let store = cluster.lock().unwrap();
        if code == StatusCode::SERVICE_UNAVAILABLE {
            assert_eq!(store.launches, 2);
            assert!(store.pod.is_some());
        } else {
            assert_eq!(store.launches, 1);
            assert_eq!(obs.phase, TargetPhase::Failed);
            assert!(!obs.message.unwrap().as_str().contains("private"));
            assert!(store.pod.is_none());
        }
    }
}

#[tokio::test]
async fn restart_checks_the_container_start_time_not_the_age_of_a_running_target() {
    for (started_at, phase) in [
        ("2000-01-01T00:01:00Z", TargetPhase::Active),
        ("2000-01-01T00:26:00Z", TargetPhase::Failed),
    ] {
        let cluster = Cluster::default();
        let backend = provider(&cluster, config());
        backend.create(request()).await.unwrap();
        backend.sweep().await.unwrap();
        {
            let mut store = cluster.lock().unwrap();
            store.environment.as_mut().unwrap()["metadata"]["creationTimestamp"] =
                json!("2000-01-01T00:00:00Z");
            store.pod.as_mut().unwrap()["status"] = json!({"phase":"Running","podIP":"10.1.2.3",
                "containerStatuses":[{"name":"envd","ready":true,"restartCount":0,"image":"agent","imageID":"",
                "state":{"running":{"startedAt":started_at}}}]});
        }
        let restarted = provider(&cluster, config());
        restarted.sweep().await.unwrap();
        assert_eq!(
            restarted
                .get(GetTargetParams { target: target() })
                .await
                .unwrap()
                .phase,
            phase
        );
        sync_cache(&restarted, &cluster);
        assert_eq!(
            restarted.route(target()).await.is_ok(),
            phase == TargetPhase::Active
        );
    }
}

pub(crate) fn persistent_config() -> Config {
    let mut cfg = config();
    cfg.templates[0].workspace = Some(
        serde_json::from_value(json!({"size":"1Gi","storageClassName":"local-path"})).unwrap(),
    );
    cfg
}

pub(crate) fn schedule(store: &mut Store, uid: &str, ip: &str) {
    let set = store.set.as_ref().unwrap();
    let mut p = set["spec"]["template"].clone();
    p["metadata"]["uid"] = json!(uid);
    p["metadata"]["name"] = json!("ls-cr-uid-0");
    p["metadata"]["ownerReferences"] = json!([{"apiVersion":"apps/v1","kind":"StatefulSet","controller":true,"uid":"set-uid","name":"ls-cr-uid"}]);
    p["status"] = json!({"phase":"Running","podIP":ip,"containerStatuses":[{"name":"envd","ready":true,"restartCount":0,"image":"agent","imageID":"","state":{"running":{"startedAt":NOW}}}]});
    store.pod = Some(p);
    store.claim.as_mut().unwrap()["status"] = json!({"phase":"Bound"});
}

async fn persistent_cluster() -> Cluster {
    let cluster = Cluster::default();
    let backend = provider(&cluster, persistent_config());
    assert_eq!(
        backend.create(request()).await.unwrap().target_id,
        target().target_id
    );
    backend.sweep().await.unwrap();
    backend.sweep().await.unwrap();
    schedule(&mut cluster.lock().unwrap(), "original", "10.0.0.1");
    backend.sweep().await.unwrap();
    cluster
}

async fn finish_close(cluster: &Cluster) {
    let close = CloseTargetParams { target: target() };
    let backend = provider(cluster, config());
    sync_cache(&backend, cluster);
    assert_eq!(
        backend.close(close.clone()).await.unwrap().phase,
        TargetPhase::Closing
    );
    assert_eq!(
        backend.route(target()).await,
        Err(DataRouteRefusal::Gone {})
    );
    for _ in 0..7 {
        provider(cluster, config()).sweep().await.unwrap();
    }
    assert_eq!(
        backend.close(close).await.unwrap().phase,
        TargetPhase::Closed
    );
    assert!(cluster.lock().unwrap().environment.is_none());
}

#[test]
fn workspace_catalog_reports_capacity_and_validates_requests() {
    let mut cfg = persistent_config();
    let t = &mut cfg.templates[0];
    let desc = t.describe().unwrap();
    assert_eq!(desc.metadata.get("workspace"), Some("persistent"));
    assert_eq!(desc.resources.unwrap().disk_bytes, Some(1 << 30));
    t.workspace = Some(serde_json::from_value(json!({"size":"2Gi"})).unwrap());
    assert!(t.describe().is_ok());
    t.workspace.as_mut().unwrap().storage_class_name = Some("bad/class".into());
    assert!(t.describe().is_err());
    t.workspace = Some(serde_json::from_value(json!({"size":"0Gi"})).unwrap());
    assert!(t.describe().is_err());
}

#[tokio::test]
async fn workspace_binds_before_launch_and_replaces_only_the_pod() {
    let cluster = Cluster::default();
    let backend = provider(&cluster, persistent_config());
    backend.create(request()).await.unwrap();
    cluster.lock().unwrap().fail_status_once = true;
    backend.sweep().await.unwrap();
    assert!(cluster.lock().unwrap().set.is_none());
    // Reconcile from the approved snapshot even after catalog removal.
    let restarted = provider(&cluster, config());
    restarted.sweep().await.unwrap();
    restarted.sweep().await.unwrap();
    sync_cache(&restarted, &cluster);
    assert_eq!(
        restarted.route(target()).await,
        Err(DataRouteRefusal::Booting {})
    );
    {
        let mut store = cluster.lock().unwrap();
        let claim = store.claim.as_ref().unwrap();
        assert_eq!(claim["spec"]["accessModes"], json!(["ReadWriteOnce"]));
        assert_eq!(claim["spec"]["storageClassName"], "local-path");
        assert_eq!(claim["spec"]["resources"]["requests"]["storage"], "1Gi");
        let service = &store.service.as_ref().unwrap()["spec"];
        assert_eq!(service["clusterIP"], "None");
        assert_eq!(service["type"], "ClusterIP");
        let set = &store.set.as_ref().unwrap()["spec"];
        assert_eq!(set["replicas"], 1);
        assert!(set["volumeClaimTemplates"].is_null());
        assert_eq!(set["serviceName"], "ls-cr-uid");
        assert_eq!(set["selector"]["matchLabels"], service["selector"]);
        let template = &set["template"];
        assert!(template["metadata"]["finalizers"].is_null());
        assert!(template["metadata"]["ownerReferences"].is_null());
        assert_eq!(template["spec"]["restartPolicy"], "Always");
        let volumes = template["spec"]["volumes"].as_array().unwrap();
        assert!(volumes.contains(
            &json!({"name":"workspace","persistentVolumeClaim":{"claimName":"ls-cr-uid"}})
        ));
        assert!(volumes.contains(&json!({"name":"state","emptyDir":{}})));
        schedule(&mut store, "original", "10.0.0.1");
    }
    restarted.sweep().await.unwrap();
    sync_cache(&restarted, &cluster);
    assert_eq!(
        restarted.route(target()).await.unwrap(),
        "10.0.0.1:19091".parse().unwrap()
    );
    {
        let mut store = cluster.lock().unwrap();
        store.environment.as_mut().unwrap()["metadata"]["creationTimestamp"] =
            json!("2000-01-01T00:00:00Z");
        store.pod = None;
    }
    restarted.sweep().await.unwrap();
    sync_cache(&restarted, &cluster);
    assert_eq!(
        restarted.route(target()).await,
        Err(DataRouteRefusal::Booting {})
    );
    schedule(&mut cluster.lock().unwrap(), "replacement", "10.0.0.2");
    let cold = provider(&cluster, config());
    sync_cache(&cold, &cluster);
    // Watch delivery exposes the replacement before the next sweep.
    assert_eq!(
        cold.route(target()).await.unwrap(),
        "10.0.0.2:19091".parse().unwrap()
    );
    cold.sweep().await.unwrap();
    assert_eq!(
        cold.create(request()).await.unwrap().target_id,
        target().target_id
    );
    let store = cluster.lock().unwrap();
    assert_eq!(store.claims, 1);
    assert_eq!(store.launches, 0);
    assert_eq!(
        store.environment.as_ref().unwrap()["status"]["podUid"],
        "replacement"
    );
}

#[tokio::test]
async fn missing_deleted_or_lost_claim_never_gets_reprovisioned() {
    for case in ["missing", "terminating", "lost"] {
        let cluster = persistent_cluster().await;
        {
            let mut store = cluster.lock().unwrap();
            match case {
                "missing" => store.claim = None,
                "terminating" => {
                    store.claim.as_mut().unwrap()["metadata"]["deletionTimestamp"] = json!(NOW)
                }
                _ => store.claim.as_mut().unwrap()["status"]["phase"] = json!("Lost"),
            }
        }
        let backend = provider(&cluster, config());
        sync_cache(&backend, &cluster);
        assert!(matches!(
            backend.route(target()).await,
            Err(DataRouteRefusal::Failed { .. })
        ));
        for _ in 0..5 {
            provider(&cluster, config()).sweep().await.unwrap();
        }
        assert_eq!(
            backend
                .get(GetTargetParams { target: target() })
                .await
                .unwrap()
                .phase,
            TargetPhase::Failed
        );
        {
            let store = cluster.lock().unwrap();
            assert!(store.pod.is_none() && store.set.is_none());
            assert_eq!(store.claims, 1);
        }
        finish_close(&cluster).await;
        assert!(cluster.lock().unwrap().claim.is_none());
    }
}

#[tokio::test]
async fn workspace_cleanup_resumes_at_every_provisioning_stage() {
    for steps in 0..=3 {
        let cluster = Cluster::default();
        let backend = provider(&cluster, persistent_config());
        backend.create(request()).await.unwrap();
        for _ in 0..steps {
            backend.sweep().await.unwrap()
        }
        if steps == 3 {
            schedule(&mut cluster.lock().unwrap(), "replica", "10.0.0.1");
        }
        finish_close(&cluster).await;
        let store = cluster.lock().unwrap();
        assert!(
            store.pod.is_none()
                && store.set.is_none()
                && store.service.is_none()
                && store.claim.is_none()
        );
    }
}

#[tokio::test]
async fn foreign_workspace_resources_are_never_routed_or_deleted() {
    for case in [POD, SET, PVC, SERVICE] {
        let cluster = persistent_cluster().await;
        {
            let mut store = cluster.lock().unwrap();
            match case {
                POD => {
                    store.pod.as_mut().unwrap()["metadata"]["ownerReferences"][0]["uid"] =
                        json!("foreign-set")
                }
                SET => store.set.as_mut().unwrap()["metadata"]["uid"] = json!("foreign-set"),
                PVC => store.claim.as_mut().unwrap()["metadata"]["uid"] = json!("foreign-claim"),
                _ => {
                    store.service.as_mut().unwrap()["metadata"]["ownerReferences"][0]["uid"] =
                        json!("foreign-owner")
                }
            }
        }
        let backend = provider(&cluster, config());
        sync_cache(&backend, &cluster);
        assert!(matches!(
            backend.route(target()).await,
            Err(DataRouteRefusal::Failed { .. })
        ));
        finish_close(&cluster).await;
        let store = cluster.lock().unwrap();
        let survivor = match case {
            POD => &store.pod,
            SET => &store.set,
            PVC => &store.claim,
            _ => &store.service,
        };
        assert!(survivor.is_some(), "{case}");
    }
}

#[tokio::test]
async fn close_recovers_when_set_creation_commits_before_the_status_write() {
    let cluster = Cluster::default();
    let backend = provider(&cluster, persistent_config());
    backend.create(request()).await.unwrap();
    backend.sweep().await.unwrap();
    cluster.lock().unwrap().fail_status_once = true;
    backend.sweep().await.unwrap();
    {
        let mut store = cluster.lock().unwrap();
        assert!(store.environment.as_ref().unwrap()["status"]["statefulSetUid"].is_null());
        schedule(&mut store, "replica", "10.0.0.1");
    }
    finish_close(&cluster).await;
    let store = cluster.lock().unwrap();
    assert!(
        store.pod.is_none()
            && store.set.is_none()
            && store.claim.is_none()
            && store.service.is_none()
    );
}

#[tokio::test]
async fn workspace_timeout_stops_compute_but_preserves_the_claim_until_close() {
    let cluster = Cluster::default();
    let backend = provider(&cluster, persistent_config());
    backend.create(request()).await.unwrap();
    backend.sweep().await.unwrap();
    backend.sweep().await.unwrap();
    cluster.lock().unwrap().environment.as_mut().unwrap()["metadata"]["creationTimestamp"] =
        json!("2000-01-01T00:00:00Z");
    for _ in 0..3 {
        backend.sweep().await.unwrap()
    }
    {
        let store = cluster.lock().unwrap();
        assert!(store.set.is_none() && store.service.is_none());
        assert_eq!(store.claim.as_ref().unwrap()["metadata"]["uid"], "pvc-uid");
        assert!(
            store.environment.as_ref().unwrap()["status"]["failure"]
                .as_str()
                .unwrap()
                .contains("25 minutes")
        );
    }
    finish_close(&cluster).await;
    assert!(cluster.lock().unwrap().claim.is_none());
}

#[tokio::test]
async fn persistent_crash_loop_is_not_a_successful_first_launch() {
    let cluster = Cluster::default();
    let backend = provider(&cluster, persistent_config());
    backend.create(request()).await.unwrap();
    backend.sweep().await.unwrap();
    backend.sweep().await.unwrap();
    {
        let mut store = cluster.lock().unwrap();
        schedule(&mut store, "broken", "10.0.0.1");
        let status = &mut store.pod.as_mut().unwrap()["status"]["containerStatuses"][0];
        status["ready"] = json!(false);
        status["state"] = json!({"waiting":{"reason":"CrashLoopBackOff"}});
    }
    backend.sweep().await.unwrap();
    sync_cache(&backend, &cluster);
    assert_eq!(
        backend.route(target()).await,
        Err(DataRouteRefusal::Booting {})
    );
    cluster.lock().unwrap().environment.as_mut().unwrap()["metadata"]["creationTimestamp"] =
        json!("2000-01-01T00:00:00Z");
    backend.sweep().await.unwrap();
    sync_cache(&backend, &cluster);
    assert!(matches!(
        backend.route(target()).await,
        Err(DataRouteRefusal::Failed { .. })
    ));
}

mod application;
mod network;

#[tokio::test]
async fn successful_guest_handshake_still_requires_live_verification() {
    struct Reject(std::net::SocketAddr);
    #[async_trait::async_trait]
    impl crate::relay::RouteLookup for Reject {
        async fn lookup(&self, _: TargetRef) -> Result<std::net::SocketAddr, DataRouteRefusal> {
            Ok(self.0)
        }

        async fn verify(
            &self,
            _: TargetRef,
            address: std::net::SocketAddr,
        ) -> Result<(), DataRouteRefusal> {
            assert_eq!(address, self.0);
            Err(DataRouteRefusal::Booting {})
        }
    }

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let routes = Reject(listener.local_addr().unwrap());
    let guest = async {
        let (stream, _) = listener.accept().await.unwrap();
        tokio_tungstenite::accept_async(stream).await.unwrap()
    };
    let (_, result) = tokio::time::timeout(std::time::Duration::from_secs(3), async {
        tokio::join!(guest, crate::relay::dial(&routes, target()))
    })
    .await
    .unwrap();
    assert!(matches!(result, Err(DataRouteRefusal::Booting {})));
}
