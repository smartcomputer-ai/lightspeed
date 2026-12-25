use crate::resource::{FINALIZER, LightspeedEnvironment, MANAGED_BY, MANAGER, TARGET_ID};
use k8s_openapi::{
    api::core::v1::{
        Capabilities, Container, ContainerPort, EmptyDirVolumeSource, EnvVar, LocalObjectReference,
        Pod, PodSecurityContext, PodSpec, ResourceRequirements, SeccompProfile, SecurityContext,
        Volume, VolumeMount,
    },
    apimachinery::pkg::api::resource::Quantity,
};
use kube::{Resource, ResourceExt, api::ObjectMeta};
use std::{
    collections::BTreeMap,
    net::{IpAddr, SocketAddr},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

pub(crate) const APPLICATION_PORT: &str = "environments.lightspeed.ai/application-port";
pub(crate) const PORT: u16 = 19091;
const MOUNTS: [(&str, &str); 3] = [
    ("workspace", "/workspace"),
    ("tmp", "/tmp"),
    ("state", "/var/lib/lightspeed-envd"),
];

pub(crate) fn pod_name(uid: &str) -> String {
    format!("ls-{uid}")
}

pub(crate) fn child_metadata(cr: &LightspeedEnvironment) -> ObjectMeta {
    let owner = cr
        .controller_owner_ref(&())
        .expect("persisted environment has name and UID");
    ObjectMeta {
        name: Some(pod_name(&owner.uid)),
        labels: Some(
            [
                (MANAGED_BY.into(), MANAGER.into()),
                (
                    "app.kubernetes.io/name".into(),
                    "lightspeed-environment".into(),
                ),
                (TARGET_ID.into(), owner.uid.clone()),
            ]
            .into(),
        ),
        owner_references: Some(vec![owner]),
        ..Default::default()
    }
}

pub(crate) fn workload(cr: &LightspeedEnvironment, secrets: &[LocalObjectReference]) -> Pod {
    let template = &cr.spec.template;
    let resources: BTreeMap<_, _> = [
        ("cpu".to_owned(), Quantity(template.cpu.clone())),
        ("memory".to_owned(), Quantity(template.memory.clone())),
        (
            "ephemeral-storage".to_owned(),
            Quantity(template.ephemeral_storage.clone()),
        ),
    ]
    .into();
    let env = [
        ("LIGHTSPEED_ENVD_LISTEN", "0.0.0.0:19091"),
        ("LIGHTSPEED_ENVD_CWD", "/workspace"),
        ("LIGHTSPEED_ENVD_FS_ROOT", "/workspace"),
        // envd chmods its state directory; the emptyDir mount itself is owned by root.
        (
            "LIGHTSPEED_ENVD_STATE_DIR",
            "/var/lib/lightspeed-envd/state",
        ),
        ("HOME", "/workspace"),
    ]
    .into_iter()
    .map(|(name, value)| EnvVar {
        name: name.into(),
        value: Some(value.into()),
        ..Default::default()
    })
    .collect();
    let container = Container {
        name: "envd".into(),
        image: Some(template.image.clone()),
        working_dir: Some("/workspace".into()),
        env: Some(env),
        ports: Some(vec![ContainerPort {
            container_port: PORT.into(),
            name: Some("envd".into()),
            ..Default::default()
        }]),
        resources: Some(ResourceRequirements {
            limits: Some(resources.clone()),
            requests: Some(resources),
            ..Default::default()
        }),
        volume_mounts: Some(
            MOUNTS
                .map(|(name, path)| VolumeMount {
                    name: name.into(),
                    mount_path: path.into(),
                    ..Default::default()
                })
                .into(),
        ),
        security_context: Some(SecurityContext {
            allow_privilege_escalation: Some(false),
            privileged: Some(false),
            read_only_root_filesystem: Some(true),
            capabilities: Some(Capabilities {
                drop: Some(vec!["ALL".into()]),
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    };
    let mut metadata = child_metadata(cr);
    if let Some(port) = template.application_port {
        metadata
            .labels
            .get_or_insert_default()
            .insert(APPLICATION_PORT.into(), port.to_string());
    }
    Pod {
        metadata: ObjectMeta {
            // Retain deletion evidence even if the provider crashes before recording podUid.
            finalizers: Some(vec![FINALIZER.into()]),
            ..metadata
        },
        spec: Some(PodSpec {
            image_pull_secrets: (!secrets.is_empty()).then(|| secrets.to_vec()),
            automount_service_account_token: Some(false),
            enable_service_links: Some(false),
            restart_policy: Some("Never".into()),
            termination_grace_period_seconds: Some(10),
            security_context: Some(PodSecurityContext {
                run_as_non_root: Some(true),
                run_as_user: Some(1000),
                run_as_group: Some(1000),
                fs_group: Some(1000),
                seccomp_profile: Some(SeccompProfile {
                    type_: "RuntimeDefault".into(),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            containers: vec![container],
            volumes: Some(
                MOUNTS
                    .map(|(name, _)| Volume {
                        name: name.into(),
                        empty_dir: Some(EmptyDirVolumeSource::default()),
                        ..Default::default()
                    })
                    .into(),
            ),
            ..Default::default()
        }),
        ..Default::default()
    }
}

pub(crate) fn owned(pod: &impl ResourceExt, cr: &LightspeedEnvironment) -> bool {
    pod.owner_references().iter().any(|r| {
        r.controller == Some(true)
            && r.kind == "LightspeedEnvironment"
            && r.api_version == "environments.lightspeed.ai/v1alpha1"
            && Some(&r.uid) == cr.metadata.uid.as_ref()
            && Some(&r.name) == cr.metadata.name.as_ref()
            && pod.labels().get(TARGET_ID) == Some(&r.uid)
            && pod.name_any() == pod_name(&r.uid)
    })
}

// Messages from kubelet and admission webhooks may contain private image
// names, registry errors, or node details. Only surface known reason codes.
pub(crate) fn pending_reason(pod: Option<&Pod>) -> &'static str {
    let Some(status) = pod.and_then(|p| p.status.as_ref()) else {
        return "waiting for Pod creation";
    };
    if status.conditions.iter().flatten().any(|c| {
        c.type_ == "PodScheduled"
            && c.status == "False"
            && c.reason.as_deref() == Some("Unschedulable")
    }) {
        return "Unschedulable: waiting for a suitable node";
    }
    let waiting = status
        .container_statuses
        .iter()
        .flatten()
        .find(|c| c.name == "envd")
        .and_then(|c| c.state.as_ref()?.waiting.as_ref()?.reason.as_deref());
    match waiting {
        Some("CrashLoopBackOff") => "CrashLoopBackOff: envd is restarting",
        Some("ImagePullBackOff") => "ImagePullBackOff: retrying workload image pull",
        Some("ErrImagePull") => "ErrImagePull: check the image and workload pull secret",
        Some("CreateContainerConfigError") => {
            "CreateContainerConfigError: check workload configuration"
        }
        Some("CreateContainerError") => "CreateContainerError: waiting for container creation",
        Some("ContainerCreating") => "ContainerCreating: starting envd",
        Some("InvalidImageName") => "InvalidImageName: invalid workload image",
        _ => "waiting for Pod startup",
    }
}

fn startup_deadline(cr: &LightspeedEnvironment) -> Option<i64> {
    Some(cr.metadata.creation_timestamp.as_ref()?.0.as_second() + 25 * 60)
}

// A pending workload may stop generating events altogether.
pub(crate) fn startup_delay(cr: &LightspeedEnvironment) -> Option<Duration> {
    let deadline = Duration::from_secs(startup_deadline(cr)?.try_into().ok()?);
    let remaining = deadline.checked_sub(SystemTime::now().duration_since(UNIX_EPOCH).ok()?)?;
    (!remaining.is_zero()).then_some(remaining)
}

// Use the persisted CR creation time, including time spent waiting for admission.
// Once running, compare the actual start time so a restart never expires a
// healthy long-lived Pod or adopts a container started after the deadline.
pub(crate) fn startup_failure(cr: &LightspeedEnvironment, pod: Option<&Pod>) -> Option<String> {
    let deadline = startup_deadline(cr)?;
    let status = pod.and_then(|p| p.status.as_ref());
    let started = status
        .filter(|s| s.phase.as_deref() == Some("Running"))
        .and_then(|s| s.container_statuses.as_ref())
        .and_then(|containers| containers.iter().find(|c| c.name == "envd" && c.ready))
        .and_then(|c| c.state.as_ref()?.running.as_ref()?.started_at.as_ref());
    let observed = match started {
        Some(at) => at.0.as_second(),
        None => std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_secs() as i64,
    };
    (observed >= deadline)
        .then(|| format!("Pod startup exceeded 25 minutes: {}", pending_reason(pod)))
}

pub(crate) fn failure(cr: &LightspeedEnvironment, pod: Option<&Pod>) -> Option<String> {
    let expected = cr.status.as_ref().and_then(|s| s.pod_uid.as_ref());
    let Some(pod) = pod else {
        return expected
            .map(|_| "ephemeral Pod disappeared".into())
            .or_else(|| startup_failure(cr, None));
    };
    if !owned(pod, cr) || expected.is_some_and(|id| Some(id) != pod.metadata.uid.as_ref()) {
        return Some("Pod identity changed".into());
    }
    if pod.metadata.deletion_timestamp.is_some() {
        return Some("ephemeral Pod was deleted".into());
    }
    let Some(status) = pod.status.as_ref() else {
        return startup_failure(cr, Some(pod));
    };
    if matches!(status.phase.as_deref(), Some("Failed" | "Succeeded")) {
        return Some(
            match status.reason.as_deref() {
                Some("Evicted") => "ephemeral Pod evicted",
                _ => "ephemeral Pod terminated",
            }
            .into(),
        );
    }
    if status.container_statuses.iter().flatten().any(|c| {
        c.name == "envd"
            && (c.restart_count > 0 || c.state.as_ref().is_some_and(|s| s.terminated.is_some()))
    }) {
        return Some("envd container exited".into());
    }
    startup_failure(cr, Some(pod))
}

pub(crate) fn address(pod: &Pod) -> Option<SocketAddr> {
    let spec = pod.spec.as_ref()?;
    let status = pod.status.as_ref()?;
    if spec.host_network.unwrap_or(false)
        || status.phase.as_deref() != Some("Running")
        || pod.metadata.deletion_timestamp.is_some()
    {
        return None;
    }
    let ip = status.pod_ip.as_ref()?.parse::<IpAddr>().ok()?;
    let private = match ip {
        IpAddr::V4(v) => v.is_private(),
        IpAddr::V6(v) => v.is_unique_local(),
    };
    (private && status.host_ip.as_ref() != status.pod_ip.as_ref())
        .then(|| SocketAddr::new(ip, PORT))
}
