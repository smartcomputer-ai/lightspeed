//! One NetworkPolicy per machine, with everything it may reach. Policies only
//! add up, so the chart's own policy allows no outgoing connection at all.

use std::{collections::BTreeMap, net::IpAddr};

use anyhow::{Context, Result, ensure};
use environment_protocol::{
    control::{
        network::{NetworkAccess, NetworkObservation, SetTargetNetworkParams},
        target::{TargetObservation, TargetPhase},
    },
    error::ProtocolError,
    metadata::DescriptiveText,
};
use futures_util::{StreamExt, stream::FuturesUnordered};
use k8s_openapi::{
    api::networking::v1::{NetworkPolicy, NetworkPolicySpec},
    apimachinery::pkg::apis::meta::v1::LabelSelector,
};
use kube::{
    ResourceExt,
    api::{ObjectMeta, Patch, PatchParams, PostParams},
};
use serde_json::json;

use crate::{
    Kubernetes,
    backend::{bounded, unavailable},
    network::Plan,
    pod,
    resource::{Access, LightspeedEnvironment as Environment, MANAGER, Network, TARGET_ID, name},
};

/// The addresses behind the names, for a restart of the operator.
const ADDRESSES: &str = "environments.lightspeed.ai/addresses";
/// Kubernetes allows 256 KiB for all annotations of an object.
const MAX_ADDRESSES_BYTES: usize = 200 * 1024;
const LOOKUPS: usize = 16;

type Addresses = BTreeMap<String, Vec<IpAddr>>;

fn addresses(policy: &NetworkPolicy) -> Addresses {
    policy
        .annotations()
        .get(ADDRESSES)
        .and_then(|text| serde_json::from_str(text).ok())
        .unwrap_or_default()
}

/// Whether `current` allows exactly what `wanted` does, for this machine.
fn in_place(current: &NetworkPolicy, wanted: &NetworkPolicy, cr: &Environment) -> bool {
    let (Some(current_spec), Some(wanted_spec)) = (&current.spec, &wanted.spec) else {
        return false;
    };
    let egress = |spec: &NetworkPolicySpec| spec.egress.clone().unwrap_or_default();
    pod::owned(current, cr)
        && current.metadata.deletion_timestamp.is_none()
        && current_spec.pod_selector == wanted_spec.pod_selector
        && current_spec.policy_types == wanted_spec.policy_types
        && egress(current_spec) == egress(wanted_spec)
}

impl Kubernetes {
    /// The policy that a machine should have now, and what comes of each
    /// destination with it. Names without an answer are looked up.
    fn wanted_policy(
        &self,
        cr: &Environment,
        current: Option<&NetworkPolicy>,
    ) -> (NetworkPolicy, Plan) {
        let mut earlier = None;
        let mut found = Addresses::new();
        let mut plan = self.installation.plan(cr.spec.network.as_ref(), |name| {
            let earlier = earlier.get_or_insert_with(|| current.map(addresses).unwrap_or_default());
            let known = earlier.get(name).map_or(&[][..], Vec::as_slice);
            let lookup = self.names.look_up(name, known);
            if let crate::names::Lookup::Addresses(addresses) = &lookup {
                found.insert(name.to_owned(), addresses.clone());
            }
            lookup
        });
        // Without a label, the policy would select every machine.
        let uid = cr.uid().expect("persisted environment has a UID");
        let annotations = (!found.is_empty())
            .then(|| serde_json::to_string(&found).expect("addresses are JSON"))
            .filter(|text| text.len() <= MAX_ADDRESSES_BYTES)
            .map(|text| [(ADDRESSES.to_owned(), text)].into());
        let policy = NetworkPolicy {
            spec: Some(NetworkPolicySpec {
                pod_selector: Some(LabelSelector {
                    match_labels: Some([(TARGET_ID.into(), uid)].into()),
                    ..Default::default()
                }),
                policy_types: Some(vec!["Egress".into()]),
                egress: Some(std::mem::take(&mut plan.egress)),
                ingress: None,
            }),
            metadata: ObjectMeta {
                annotations,
                ..pod::child_metadata(cr)
            },
        };
        (policy, plan)
    }

    pub(crate) fn policy_differs(&self, cr: &Environment, current: Option<&NetworkPolicy>) -> bool {
        if cr.metadata.deletion_timestamp.is_some()
            || cr.status.as_ref().is_some_and(|s| s.failure.is_some())
        {
            return false;
        }
        let (wanted, _) = self.wanted_policy(cr, current);
        !current.is_some_and(|current| in_place(current, &wanted, cr))
    }

    /// Put the rules of a machine in place. Whatever starts its programs
    /// comes after this, and not at all if it fails.
    pub(crate) async fn apply_policy(&self, cr: &Environment) -> Result<()> {
        let name = pod::pod_name(&cr.uid().context("missing CR UID")?);
        let current = self
            .policies
            .get_opt(&name)
            .await
            .context("read the network policy")?;
        let (wanted, _) = self.wanted_policy(cr, current.as_ref());
        if current.is_some_and(|current| in_place(&current, &wanted, cr)) {
            return Ok(());
        }
        let applied = self
            .policies
            .patch(
                &name,
                &PatchParams::apply(MANAGER).force(),
                &Patch::Apply(&wanted),
            )
            .await
            .context("write the network policy")?;
        ensure!(
            in_place(&applied, &wanted, cr),
            "the cluster changed the network policy while it was written"
        );
        Ok(())
    }

    /// Fill in the network as realized. A provider that does not vouch for
    /// the cluster reports none.
    pub(crate) fn observe_policy(
        &self,
        cr: &Environment,
        current: Option<&NetworkPolicy>,
        obs: &mut TargetObservation,
    ) {
        let (wanted, plan) = self.wanted_policy(cr, current);
        let applied = current.is_some_and(|current| in_place(current, &wanted, cr));
        if !applied && matches!(obs.phase, TargetPhase::Provisioning | TargetPhase::Active) {
            obs.message = DescriptiveText::lossy("waiting for the network policy");
        }
        if !self.enforced {
            return;
        }
        // Until the policy matches, we can vouch for no restriction. Report
        // the initial open network so the caller keeps trying the change.
        // Even an empty list of destinations needs a policy to take effect.
        let network = cr.spec.network.as_ref().filter(|_| applied);
        obs.network = Some(NetworkObservation {
            revision: network.map_or(0, |n| n.revision),
            access: match network.map(|n| n.access) {
                Some(Access::Restricted) => NetworkAccess::Restricted,
                Some(Access::Open) | None => NetworkAccess::Open,
            },
            destinations: if applied {
                plan.destinations
            } else {
                Vec::new()
            },
        });
    }

    /// Helm does not update CRDs. With one from an earlier version, the API
    /// server drops the network without an error, and a restricted machine
    /// would start open. So see first what it would store.
    pub(crate) async fn check_network_is_stored(
        &self,
        desired: &Environment,
    ) -> Result<(), ProtocolError> {
        let params = PostParams {
            dry_run: true,
            ..Default::default()
        };
        let stored = self
            .environments
            .create(&params, desired)
            .await
            .map_err(unavailable)?;
        stored_as(&stored, desired.spec.network.as_ref())
    }

    pub(crate) async fn change_network(
        &self,
        params: SetTargetNetworkParams,
    ) -> Result<TargetObservation, ProtocolError> {
        bounded(async {
            let owner = params.target.owner;
            let key = name(&owner);
            let _guard = self.lock(&key).lock().await;
            let mut cr = self
                .lookup(&owner, params.target.target_id.as_ref())
                .await?
                .ok_or_else(|| ProtocolError::not_found("target not found"))?;
            if cr.metadata.deletion_timestamp.is_some() {
                return Ok(self.inspect(owner, cr).await?.0);
            }
            let wanted = Network::from(params.network);
            let known = cr.spec.network.as_ref();
            // An older change that arrives late has no effect.
            if known.is_none_or(|known| known.revision < wanted.revision) {
                let patch = Patch::Merge(json!({
                    "metadata": {"uid": cr.uid(), "resourceVersion": cr.resource_version()},
                    "spec": {"network": wanted},
                }));
                cr = self
                    .environments
                    .patch(&key, &Default::default(), &patch)
                    .await
                    .map_err(unavailable)?;
                stored_as(&cr, Some(&wanted))?;
                self.cache.observe_local(&cr);
            } else if known.is_some_and(|known| known.revision == wanted.revision)
                && known != Some(&wanted)
            {
                return Err(ProtocolError::invalid_field(
                    "network.revision",
                    format!("revision {} is another network already", wanted.revision),
                ));
            }
            if cr.status.as_ref().is_none_or(|s| s.failure.is_none())
                && let Err(error) = self.apply_policy(&cr).await
            {
                // The change is stored, and the reconciler tries again.
                eprintln!("network of {key}: {error:#}");
                self.cache.enqueue(key);
            }
            Ok(self.inspect(owner, cr).await?.0)
        })
        .await
    }

    /// Look up the names of all restricted machines, and change the policies
    /// of those that use a name whose addresses changed.
    pub(crate) async fn follow_names(&self) {
        let mut lookups = FuturesUnordered::new();
        loop {
            tokio::select! {
                name = self.names.due(), if lookups.len() < LOOKUPS => {
                    lookups.push(async move {
                        let changed = self.names.refresh(&name).await;
                        (name, changed)
                    });
                }
                Some((name, changed)) = lookups.next(), if !lookups.is_empty() => {
                    self.name_refreshed(&name, changed);
                }
            }
        }
    }

    pub(crate) fn name_refreshed(&self, name: &str, changed: bool) {
        let users = self.cache.environments_with(|cr| {
            cr.spec.network.as_ref().is_some_and(|network| {
                network.access == Access::Restricted
                    && network.destinations.iter().any(|d| d.host == name)
            })
        });
        if users.is_empty() {
            self.names.forget(name);
        } else if changed {
            for user in users {
                self.cache.enqueue(user);
            }
        }
    }
}

fn stored_as(cr: &Environment, network: Option<&Network>) -> Result<(), ProtocolError> {
    if cr.spec.network.as_ref() == network {
        return Ok(());
    }
    eprintln!("the CRD lightspeedenvironments.environments.lightspeed.ai is out of date");
    Err(ProtocolError::unavailable(
        "the cluster cannot store the network of a machine: its LightspeedEnvironment CRD is older than the operator",
    ))
}
