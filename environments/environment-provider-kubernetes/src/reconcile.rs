//! Watches select keys and rule out unchanged work. Mutations use authoritative
//! state under the same owner lock as create and close.
mod events;
#[cfg(test)]
mod tests;

use std::{collections::HashMap, time::Duration};

use anyhow::{Context, Result, ensure};
use futures_util::{StreamExt, stream};
use k8s_openapi::api::core::v1::Pod;
use kube::{
    ResourceExt,
    api::{ListParams, ObjectMeta, Patch},
};
use serde_json::{Value, json};
use tokio::time::timeout;

use crate::{
    Kubernetes,
    backend::delete,
    persistent::Live,
    pod,
    resource::{
        EnvironmentStatus, FINALIZER, LightspeedEnvironment as Environment, MANAGED_BY, MANAGER,
        TARGET_ID,
    },
};

pub(crate) fn release(meta: &ObjectMeta) -> Patch<Value> {
    let keep: Vec<_> = meta
        .finalizers
        .iter()
        .flatten()
        .filter(|v| v.as_str() != FINALIZER)
        .collect();
    Patch::Merge(
        json!({"metadata":{"resourceVersion":meta.resource_version,"uid":meta.uid,"finalizers":keep}}),
    )
}

fn by_name<T: ResourceExt>(items: impl IntoIterator<Item = T>) -> HashMap<String, T> {
    items
        .into_iter()
        .map(|item| (item.name_any(), item))
        .collect()
}

fn ephemeral_change(cr: &Environment, child: Option<&Pod>) -> bool {
    if cr.metadata.deletion_timestamp.is_some() {
        return true;
    }
    let Some(status) = &cr.status else {
        return true;
    };
    if status.failure.is_some() {
        return child.is_some_and(|p| {
            pod::owned(p, cr)
                && status
                    .pod_uid
                    .as_ref()
                    .is_none_or(|uid| p.metadata.uid.as_ref() == Some(uid))
        });
    }
    status.pod_uid.is_none() || pod::failure(cr, child).is_some()
}

impl Kubernetes {
    pub(crate) async fn sweep(&self) -> Result<()> {
        let filter = ListParams::default().labels(&format!("{MANAGED_BY}={MANAGER}"));
        let environments =
            timeout(Duration::from_secs(10), self.environments.list(&filter)).await??;
        // A healthy namespace costs six lists regardless of the number of
        // workspaces. Recheck discrepancies live, just as on the watch path.
        let (pods, claims, services, sets, policies) = timeout(Duration::from_secs(10), async {
            tokio::try_join!(
                self.pods.list(&filter),
                self.claims.list(&filter),
                self.services.list(&filter),
                self.sets.list(&filter),
                self.policies.list(&filter),
            )
        })
        .await??;
        let mut pods = by_name(pods);
        let mut claims = by_name(claims);
        let mut services = by_name(services);
        let mut sets = by_name(sets);
        let mut policies = by_name(policies);
        let mut candidates = Vec::new();
        for cr in environments {
            let uid = cr.uid().context("missing CR UID")?;
            let child = pod::pod_name(&uid);
            let differs = self.policy_differs(&cr, policies.remove(&child).as_ref());
            let change = if cr.spec.template.workspace.is_some() {
                let live = Live {
                    claim: claims.remove(&child),
                    service: services.remove(&child),
                    set: sets.remove(&child),
                    pod: pods.remove(&format!("{child}-0")),
                };
                live.needs_change(&cr, &cr.status.clone().unwrap_or_default())
            } else {
                ephemeral_change(&cr, pods.remove(&child).as_ref())
            };
            if change || differs {
                candidates.push(cr.name_any());
            }
        }
        stream::iter(candidates)
            .for_each_concurrent(8, |name| async move {
                if let Err(error) = self.reconcile_live(&name).await {
                    eprintln!("sweep {name}: {error:#}");
                    self.cache.enqueue(name);
                }
            })
            .await;

        // A delayed Pod POST may commit after the CR has finished deleting.
        // Confirm absence with a fresh read before touching any orphan.
        for pod in pods.into_values() {
            let Some(owner) = pod.owner_references().iter().find(|r| {
                r.controller == Some(true)
                    && r.kind == "LightspeedEnvironment"
                    && r.api_version == "environments.lightspeed.ai/v1alpha1"
            }) else {
                continue;
            };
            if pod.labels().get(TARGET_ID) != Some(&owner.uid)
                || pod.name_any() != pod::pod_name(&owner.uid)
                || !pod.finalizers().iter().any(|f| f == FINALIZER)
            {
                continue;
            }
            if self
                .environments
                .get_opt(&owner.name)
                .await?
                .and_then(|cr| cr.uid())
                .as_ref()
                != Some(&owner.uid)
            {
                self.cleanup_pod(&pod).await?;
            }
        }
        self.reap_claims(claims.into_values()).await
    }

    async fn cleanup_pod(&self, pod: &Pod) -> Result<()> {
        let name = pod.name_any();
        if pod.metadata.deletion_timestamp.is_none() {
            self.pods
                .delete(&name, &delete(&pod.uid().context("missing Pod UID")?))
                .await?;
        } else if pod.finalizers().iter().any(|f| f == FINALIZER) {
            self.pods
                .patch(&name, &Default::default(), &release(&pod.metadata))
                .await?;
        }
        Ok(())
    }

    pub(crate) async fn record(&self, cr: &Environment, status: &EnvironmentStatus) -> Result<()> {
        if cr.status.as_ref() != Some(status) {
            let patch = Patch::Merge(json!({
                "metadata": {"uid": cr.uid(), "resourceVersion": cr.resource_version()},
                "status": status,
            }));
            self.environments
                .patch_status(&cr.name_any(), &Default::default(), &patch)
                .await?;
        }
        Ok(())
    }

    async fn reconcile_live(&self, name: &str) -> Result<()> {
        timeout(Duration::from_secs(10), self.reconcile(name)).await?
    }

    async fn reconcile(&self, name: &str) -> Result<()> {
        let _guard = self.lock(name).lock().await;
        let Some(current) = self.environments.get_opt(name).await? else {
            return Ok(());
        };
        let cr = &current;
        if cr.labels().get(MANAGED_BY).map(String::as_str) != Some(MANAGER) {
            return Ok(());
        }
        let uid = cr.uid().context("missing CR UID")?;
        if cr.spec.template.workspace.is_some() {
            return self.reconcile_persistent(cr, &uid).await;
        }
        // Never infer disappearance from an incomplete or filtered watch.
        let existing = self.pods.get_opt(&pod::pod_name(&uid)).await?;
        if cr.metadata.deletion_timestamp.is_some() {
            if let Some(pod) = existing.filter(|p| pod::owned(p, cr)) {
                self.cleanup_pod(&pod).await?;
            } else if cr.finalizers().iter().any(|f| f == FINALIZER) {
                self.environments
                    .patch(name, &Default::default(), &release(&cr.metadata))
                    .await?;
            }
            return Ok(());
        }
        ensure!(
            cr.finalizers().iter().any(|f| f == FINALIZER),
            "missing cleanup finalizer"
        );
        let mut status = cr.status.clone().unwrap_or_default();
        if status.failure.is_none() {
            status.failure = pod::failure(cr, existing.as_ref());
        }
        if status.failure.is_some() {
            self.record(cr, &status).await?;
            // Persist failure before deletion. On restart also reap any delayed
            // Pod create that committed after the startup deadline.
            if let Some(pod) = existing.filter(|p| {
                pod::owned(p, cr)
                    && status
                        .pod_uid
                        .as_ref()
                        .is_none_or(|uid| p.metadata.uid.as_ref() == Some(uid))
            }) {
                self.cleanup_pod(&pod).await?;
            }
            return Ok(());
        }
        self.apply_policy(cr).await?;
        if status.pod_uid.is_some() {
            return Ok(());
        }

        let pod = match existing {
            Some(pod) => pod,
            None => {
                cr.spec.template.describe()?;
                match self
                    .pods
                    .create(&Default::default(), &pod::workload(cr, &self.pull_secrets))
                    .await
                {
                    Ok(pod) => pod,
                    Err(kube::Error::Api(error)) if matches!(error.code, 400 | 403 | 413 | 422) => {
                        status.failure = Some(match error.code {
                            403 => "Forbidden: check Pod permissions, quota and admission policy",
                            413 => "RequestEntityTooLarge: workload specification exceeds API limits",
                            _ => "Invalid: Kubernetes rejected the workload specification",
                        }.into());
                        return self.record(cr, &status).await;
                    }
                    Err(error) => return Err(error.into()),
                }
            }
        };
        ensure!(pod::owned(&pod, cr), "unexpected Pod owner");
        status.pod_uid = Some(pod.uid().context("missing Pod UID")?);
        self.record(cr, &status).await
    }
}
