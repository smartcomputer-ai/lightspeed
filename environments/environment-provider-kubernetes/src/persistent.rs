//! A workspace outlives individual Pods, never its target. The claim is explicit
//! so that StatefulSet reconciliation cannot provision a replacement volume.
use crate::{
    Kubernetes,
    backend::delete,
    pod,
    reconcile::release,
    resource::{EnvironmentStatus, FINALIZER, LightspeedEnvironment as Environment, TARGET_ID},
};
use anyhow::{Context, Result, ensure};
use environment_protocol::{
    control::target::{PowerState, TargetObservation, TargetPhase},
    metadata::DescriptiveText,
};
use k8s_openapi::{
    api::{
        apps::v1::{StatefulSet, StatefulSetSpec},
        core::v1::{
            PersistentVolumeClaim as Claim, PersistentVolumeClaimSpec,
            PersistentVolumeClaimVolumeSource, Pod, PodSpec, PodTemplateSpec, Service, ServicePort,
            ServiceSpec, VolumeResourceRequirements,
        },
    },
    apimachinery::pkg::{api::resource::Quantity, apis::meta::v1::LabelSelector},
};
use kube::{ResourceExt, api::ObjectMeta};
use std::net::SocketAddr;

fn claim(cr: &Environment) -> Claim {
    let workspace = cr
        .spec
        .template
        .workspace
        .as_ref()
        .expect("persistent template");
    Claim {
        metadata: ObjectMeta {
            finalizers: Some(vec![FINALIZER.into()]),
            ..pod::child_metadata(cr)
        },
        spec: Some(PersistentVolumeClaimSpec {
            access_modes: Some(vec!["ReadWriteOnce".into()]),
            storage_class_name: workspace.storage_class_name.clone(),
            resources: Some(VolumeResourceRequirements {
                requests: Some([("storage".into(), Quantity(workspace.size.clone()))].into()),
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn service(cr: &Environment, uid: &str) -> Service {
    Service {
        metadata: pod::child_metadata(cr),
        spec: Some(ServiceSpec {
            type_: Some("ClusterIP".into()),
            cluster_ip: Some("None".into()),
            selector: Some([(TARGET_ID.into(), uid.into())].into()),
            ports: Some(vec![ServicePort {
                name: Some("envd".into()),
                port: pod::PORT.into(),
                ..Default::default()
            }]),
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn mounts(spec: Option<&PodSpec>, name: &str) -> bool {
    spec.and_then(|s| s.volumes.as_ref())
        .is_some_and(|volumes| {
            volumes.iter().any(|v| {
                v.name == "workspace"
                    && v.persistent_volume_claim
                        .as_ref()
                        .is_some_and(|p| p.claim_name == name)
            })
        })
}

fn owned(resource: &impl ResourceExt, cr: &Environment, expected: Option<&str>) -> bool {
    pod::owned(resource, cr)
        && resource
            .uid()
            .is_some_and(|uid| expected.is_none_or(|id| id == uid))
}

fn member(p: &Pod, name: &str, uid: &str) -> bool {
    p.name_any() == format!("{name}-0")
        && p.owner_references().iter().any(|r| {
            r.controller == Some(true)
                && r.kind == "StatefulSet"
                && r.api_version == "apps/v1"
                && r.name == name
                && r.uid == uid
        })
}

pub(crate) struct Live {
    pub(crate) claim: Option<Claim>,
    pub(crate) service: Option<Service>,
    pub(crate) set: Option<StatefulSet>,
    pub(crate) pod: Option<Pod>,
}

impl Live {
    // A watch snapshot can rule out work. Only a fresh read may authorize
    // provisioning, a durable failure, UID replacement or cleanup.
    pub(crate) fn needs_change(&self, cr: &Environment, status: &EnvironmentStatus) -> bool {
        if cr.metadata.deletion_timestamp.is_some() {
            return true;
        }
        if status.failure.is_some() {
            return self.set.is_some()
                || self.service.is_some()
                || self.pod.is_some()
                || self.claim.as_ref().is_some_and(|c| {
                    c.metadata.deletion_timestamp.is_some()
                        && c.finalizers().iter().any(|f| f == FINALIZER)
                });
        }
        status.pvc_uid.is_none()
            || status.service_uid.is_none()
            || status.stateful_set_uid.is_none()
            || self.failure(cr, status).is_some()
            || self
                .running()
                .is_some_and(|p| pod::address(p).is_some() && p.metadata.uid != status.pod_uid)
    }

    fn failure(&self, cr: &Environment, status: &EnvironmentStatus) -> Option<String> {
        if status.pvc_uid.is_none()
            && (self.set.is_some() || status.stateful_set_uid.is_some() || status.pod_uid.is_some())
        {
            return Some("workspace claim binding missing".into());
        }
        match &self.claim {
            Some(c)
                if !owned(c, cr, status.pvc_uid.as_deref())
                    || c.metadata.deletion_timestamp.is_some()
                    || c.status.as_ref().and_then(|s| s.phase.as_deref()) == Some("Lost") =>
            {
                return Some("workspace claim lost, deleting or replaced".into());
            }
            None if status.pvc_uid.is_some() => {
                return Some("workspace claim disappeared".into());
            }
            _ => {}
        }
        match &self.service {
            Some(s)
                if !owned(s, cr, status.service_uid.as_deref())
                    || s.metadata.deletion_timestamp.is_some()
                    || s.spec.as_ref().is_none_or(|spec| {
                        spec.cluster_ip.as_deref() != Some("None")
                            || spec.type_.as_deref() != Some("ClusterIP")
                            || spec
                                .external_ips
                                .as_ref()
                                .is_some_and(|ips| !ips.is_empty())
                    }) =>
            {
                return Some("workspace Service identity or configuration changed".into());
            }
            None if status.service_uid.is_some() => {
                return Some("workspace Service disappeared".into());
            }
            _ => {}
        }
        match &self.set {
            Some(s)
                if !owned(s, cr, status.stateful_set_uid.as_deref())
                    || s.metadata.deletion_timestamp.is_some()
                    || s.spec.as_ref().is_none_or(|spec| {
                        spec.replicas != Some(1)
                            || spec.service_name != s.metadata.name
                            || !mounts(spec.template.spec.as_ref(), &s.name_any())
                    }) =>
            {
                return Some("workspace StatefulSet identity or configuration changed".into());
            }
            None if status.stateful_set_uid.is_some() => {
                return Some("workspace StatefulSet disappeared".into());
            }
            _ => {}
        }
        if let (Some(p), Some(set)) = (&self.pod, &self.set)
            && (!member(p, &set.name_any(), &set.uid()?)
                || p.labels().get(TARGET_ID) != cr.metadata.uid.as_ref()
                || !mounts(p.spec.as_ref(), &set.name_any()))
        {
            return Some("workspace Pod ownership or volume changed".into());
        }
        // Only the first launch uses the target creation time. Kubernetes
        // replaces Pods independently for the rest of the target's lifetime.
        if status.pod_uid.is_none() {
            return pod::startup_failure(cr, self.pod.as_ref());
        }
        None
    }

    fn running(&self) -> Option<&Pod> {
        let p = self.pod.as_ref()?;
        if p.metadata.uid.is_none()
            || self.claim.as_ref()?.status.as_ref()?.phase.as_deref() != Some("Bound")
            || p.metadata.deletion_timestamp.is_some()
            || p.status.as_ref()?.phase.as_deref() != Some("Running")
            || !p
                .status
                .as_ref()?
                .container_statuses
                .as_ref()?
                .iter()
                .any(|c| {
                    c.name == "envd"
                        && c.ready
                        && c.state.as_ref().is_some_and(|s| s.running.is_some())
                })
        {
            return None;
        }
        Some(p)
    }

    pub(crate) fn observe(
        &self,
        cr: &Environment,
        obs: &mut TargetObservation,
    ) -> Option<SocketAddr> {
        let status = cr.status.clone().unwrap_or_default();
        if let Some(reason) = self.failure(cr, &status) {
            obs.phase = TargetPhase::Failed;
            obs.message = DescriptiveText::lossy(&reason);
        } else if status.pvc_uid.is_some()
            && status.stateful_set_uid.is_some()
            && status.service_uid.is_some()
            // Record the initial successful launch before allowing use. Later
            // replicas can serve immediately, even before reconciliation.
            && status.pod_uid.is_some()
            && let Some(addr) = self.running().and_then(pod::address)
        {
            obs.phase = TargetPhase::Active;
            obs.power = Some(PowerState::Running);
            return Some(addr);
        } else if status.pod_uid.is_some()
            && self
                .pod
                .as_ref()
                .is_some_and(|p| p.metadata.deletion_timestamp.is_some())
        {
            obs.phase = TargetPhase::Unknown;
            obs.message = DescriptiveText::lossy(
                "waiting for the previous workspace Pod to terminate before replacement",
            );
        } else {
            obs.message = DescriptiveText::lossy(
                if self
                    .claim
                    .as_ref()
                    .and_then(|c| c.status.as_ref()?.phase.as_deref())
                    != Some("Bound")
                {
                    "waiting for workspace claim binding"
                } else {
                    pod::pending_reason(self.pod.as_ref())
                },
            );
        }
        None
    }
}

impl Kubernetes {
    fn stateful_set(&self, cr: &Environment, uid: &str) -> StatefulSet {
        let name = pod::pod_name(uid);
        let mut workload = pod::workload(cr, &self.pull_secrets);
        let spec = workload.spec.as_mut().expect("workload spec");
        spec.restart_policy = Some("Always".into());
        // Pod phase alone is Running even during CrashLoopBackOff. Only
        // record the first launch after the passive daemon starts listening.
        spec.containers[0].readiness_probe = Some(k8s_openapi::api::core::v1::Probe {
            tcp_socket: Some(k8s_openapi::api::core::v1::TCPSocketAction {
                port: k8s_openapi::apimachinery::pkg::util::intstr::IntOrString::Int(
                    pod::PORT.into(),
                ),
                ..Default::default()
            }),
            period_seconds: Some(3),
            ..Default::default()
        });
        let volume = spec
            .volumes
            .iter_mut()
            .flatten()
            .find(|v| v.name == "workspace")
            .expect("workspace volume");
        volume.empty_dir = None;
        volume.persistent_volume_claim = Some(PersistentVolumeClaimVolumeSource {
            claim_name: name.clone(),
            ..Default::default()
        });
        StatefulSet {
            metadata: pod::child_metadata(cr),
            spec: Some(StatefulSetSpec {
                replicas: Some(1),
                service_name: Some(name),
                selector: LabelSelector {
                    match_labels: Some([(TARGET_ID.into(), uid.into())].into()),
                    ..Default::default()
                },
                // Copy only labels. The StatefulSet controller owns Pod identity
                // and replacement, and must never inherit our Pod finalizer.
                template: PodTemplateSpec {
                    metadata: Some(ObjectMeta {
                        labels: workload.metadata.labels,
                        ..Default::default()
                    }),
                    spec: workload.spec,
                },
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    pub(crate) async fn persistent_resources(&self, uid: &str) -> kube::Result<Live> {
        let name = pod::pod_name(uid);
        let replica = format!("{name}-0");
        let (claim, service, set, pod) = tokio::try_join!(
            self.claims.get_opt(&name),
            self.services.get_opt(&name),
            self.sets.get_opt(&name),
            self.pods.get_opt(&replica)
        )?;
        Ok(Live {
            claim,
            service,
            set,
            pod,
        })
    }

    pub(crate) async fn reconcile_persistent(&self, cr: &Environment, uid: &str) -> Result<()> {
        let live = self.persistent_resources(uid).await?;
        let mut status = cr.status.clone().unwrap_or_default();
        let closing = cr.metadata.deletion_timestamp.is_some();
        if !closing {
            ensure!(
                cr.finalizers().iter().any(|f| f == FINALIZER),
                "missing cleanup finalizer"
            );
            if status.failure.is_none() {
                status.failure = live.failure(cr, &status)
            }
            if status.failure.is_none() {
                cr.spec.template.describe()?;
                self.apply_policy(cr).await?;
                match self.provision(cr, uid, &live, &mut status).await {
                    Ok(()) => return self.record(cr, &status).await,
                    Err(kube::Error::Api(error)) if matches!(error.code, 400 | 413 | 422) => {
                        status.failure = Some(format!(
                            "Kubernetes rejected workspace provisioning (HTTP {})",
                            error.code
                        ));
                    }
                    Err(e) => return Err(e.into()),
                }
            }
            self.record(cr, &status).await?;
        }
        self.cleanup_workspace(cr, &live, &status, closing).await
    }

    async fn provision(
        &self,
        cr: &Environment,
        uid: &str,
        live: &Live,
        status: &mut EnvironmentStatus,
    ) -> kube::Result<()> {
        let params = Default::default();
        if status.pvc_uid.is_none() {
            status.pvc_uid = match &live.claim {
                Some(c) => c.uid(),
                None => self.claims.create(&params, &claim(cr)).await?.uid(),
            };
            // Commit the UID before allowing any workload to use the claim.
            // Do not wait for Bound: delayed binding needs a scheduled consumer.
            return Ok(());
        }
        if status.service_uid.is_none() {
            status.service_uid = match &live.service {
                Some(s) => s.uid(),
                None => self
                    .services
                    .create(&params, &service(cr, uid))
                    .await?
                    .uid(),
            };
        }
        if status.stateful_set_uid.is_none() {
            status.stateful_set_uid = match &live.set {
                Some(s) => s.uid(),
                None => self
                    .sets
                    .create(&params, &self.stateful_set(cr, uid))
                    .await?
                    .uid(),
            };
        }
        if let Some(p) = live.running()
            && pod::address(p).is_some()
        {
            status.pod_uid = p.uid();
        }
        Ok(())
    }

    async fn cleanup_workspace(
        &self,
        cr: &Environment,
        live: &Live,
        status: &EnvironmentStatus,
        closing: bool,
    ) -> Result<()> {
        // Stop the controller before deleting its replica. Never delete a
        // same-name resource without both ownership and a UID precondition.
        if let Some(set) = &live.set
            && owned(set, cr, status.stateful_set_uid.as_deref())
        {
            let uid = set.uid().context("missing StatefulSet UID")?;
            if status.stateful_set_uid.is_none() {
                let mut bound = status.clone();
                bound.stateful_set_uid = Some(uid.clone());
                self.record(cr, &bound).await?;
            }
            if set.metadata.deletion_timestamp.is_none() {
                self.sets.delete(&set.name_any(), &delete(&uid)).await?;
            }
            return Ok(());
        }
        if let (Some(p), Some(set_uid)) = (&live.pod, &status.stateful_set_uid)
            && member(
                p,
                &pod::pod_name(&cr.uid().context("missing CR UID")?),
                set_uid,
            )
        {
            if p.metadata.deletion_timestamp.is_none() {
                self.pods
                    .delete(&p.name_any(), &delete(&p.uid().context("missing Pod UID")?))
                    .await?;
            }
            return Ok(());
        }
        let mut pending = false;
        if let Some(s) = &live.service
            && owned(s, cr, status.service_uid.as_deref())
        {
            if s.metadata.deletion_timestamp.is_none() {
                self.services
                    .delete(
                        &s.name_any(),
                        &delete(&s.uid().context("missing Service UID")?),
                    )
                    .await?;
            }
            pending = true;
        }
        // Preserve a failed target's data until explicit close. If an operator
        // already requested claim deletion, allow Kubernetes to finish it.
        if let Some(c) = &live.claim
            && owned(c, cr, status.pvc_uid.as_deref())
            && (closing || c.metadata.deletion_timestamp.is_some())
        {
            self.cleanup_claim(c).await?;
            pending = true;
        }
        if closing && !pending && cr.finalizers().iter().any(|f| f == FINALIZER) {
            self.environments
                .patch(&cr.name_any(), &Default::default(), &release(&cr.metadata))
                .await?;
        }
        Ok(())
    }

    async fn cleanup_claim(&self, c: &Claim) -> Result<()> {
        if c.metadata.deletion_timestamp.is_none() {
            self.claims
                .delete(&c.name_any(), &delete(&c.uid().context("missing PVC UID")?))
                .await?;
        } else if c.finalizers().iter().any(|f| f == FINALIZER) {
            self.claims
                .patch(&c.name_any(), &Default::default(), &release(&c.metadata))
                .await?;
        }
        Ok(())
    }

    // Once the CR is gone we no longer have its recorded claim UID. Never
    // issue a delete here. Only unblock garbage collection already in flight
    // for a late create after the owner disappeared.
    pub(crate) async fn reap_claims(&self, claims: impl Iterator<Item = Claim>) -> Result<()> {
        for c in claims {
            let Some(r) = c.owner_references().iter().find(|r| {
                r.controller == Some(true)
                    && r.kind == "LightspeedEnvironment"
                    && r.api_version == "environments.lightspeed.ai/v1alpha1"
            }) else {
                continue;
            };
            if c.metadata.deletion_timestamp.is_some()
                && c.labels().get(TARGET_ID) == Some(&r.uid)
                && c.name_any() == pod::pod_name(&r.uid)
                && c.finalizers().iter().any(|f| f == FINALIZER)
                && self
                    .environments
                    .get_opt(&r.name)
                    .await?
                    .and_then(|cr| cr.uid())
                    .as_ref()
                    != Some(&r.uid)
            {
                self.cleanup_claim(&c).await?;
            }
        }
        Ok(())
    }
}
