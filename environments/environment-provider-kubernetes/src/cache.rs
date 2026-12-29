//! One namespace, six independent list/watch streams. Readers borrow one
//! coherent view and never await while holding the read lock.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    fmt::Write,
    sync::{Arc, RwLock, RwLockReadGuard},
    time::Duration,
};

use k8s_openapi::api::{
    apps::v1::StatefulSet,
    core::v1::{PersistentVolumeClaim as Claim, Pod, Service},
    networking::v1::NetworkPolicy,
};
use kube::{Resource, ResourceExt};
use tokio::{sync::Notify, time::Instant};

use crate::resource::{LightspeedEnvironment as Environment, TARGET_ID};

#[cfg(test)]
mod tests;
mod watch;

const MAX_AGE: Duration = Duration::from_secs(30);

#[derive(Clone, Default)]
pub(crate) struct Cache(Arc<Inner>);

#[derive(Default)]
struct Inner {
    state: RwLock<State>,
    work: Notify,
}

#[derive(Default)]
struct Health {
    // Start of a consistent full list or a checkpoint the watch has reached.
    listed: Option<Instant>,
    version: Option<String>,
    lists: u64,
    checkpoints: u64,
    refreshes: u64,
    bookmarks: u64,
    events: u64,
    errors: u64,
}

impl Health {
    fn fresh(&self, now: Instant) -> bool {
        self.listed
            .is_some_and(|start| now.duration_since(start) < MAX_AGE)
    }
}

#[derive(Default)]
struct State {
    environments: HashMap<String, Environment>,
    pods: HashMap<String, Pod>,
    claims: HashMap<String, Claim>,
    services: HashMap<String, Service>,
    sets: HashMap<String, StatefulSet>,
    policies: HashMap<String, NetworkPolicy>,
    owners: HashMap<String, String>,
    health: [Health; 6],
    queue: VecDeque<String>,
    queued: HashSet<String>,
    // Writes acknowledged before the environment watch catches up.
    local: HashMap<String, String>,
    blocked: HashMap<String, u64>,
    mutations: u64,
}

impl State {
    fn ready(&self) -> bool {
        let now = Instant::now();
        self.health.iter().all(|h| h.fresh(now))
    }

    fn block(&mut self, name: String) {
        self.mutations += 1;
        self.blocked.insert(name, self.mutations);
    }

    fn enqueue(&mut self, name: String) {
        if self.queued.insert(name.clone()) {
            self.queue.push_back(name);
        }
    }

    fn child_owner(&self, child: &impl ResourceExt) -> Option<String> {
        // StatefulSet members belong to their set, not directly to the CR.
        // Match the target UID, never just a reused name.
        let uid = child.labels().get(TARGET_ID)?;
        let name = self.owners.get(uid)?;
        child
            .owner_references()
            .iter()
            .any(|r| {
                r.controller == Some(true)
                    && match (r.api_version.as_str(), r.kind.as_str()) {
                        ("environments.lightspeed.ai/v1alpha1", "LightspeedEnvironment") => {
                            r.uid == *uid && r.name == *name
                        }
                        ("apps/v1", "StatefulSet") => r.name == crate::pod::pod_name(uid),
                        _ => false,
                    }
            })
            .then(|| name.clone())
    }
}

pub(crate) struct Snapshot<'a>(RwLockReadGuard<'a, State>);

impl Snapshot<'_> {
    pub(crate) fn environment(&self, name: &str) -> Option<&Environment> {
        if self.0.blocked.contains_key(name) {
            return None;
        }
        self.raw_environment(name)
    }

    pub(crate) fn raw_environment(&self, name: &str) -> Option<&Environment> {
        self.0.environments.get(name)
    }

    pub(crate) fn pod(&self, name: &str) -> Option<&Pod> {
        self.0.pods.get(name)
    }
    pub(crate) fn claim(&self, name: &str) -> Option<&Claim> {
        self.0.claims.get(name)
    }
    pub(crate) fn service(&self, name: &str) -> Option<&Service> {
        self.0.services.get(name)
    }
    pub(crate) fn set(&self, name: &str) -> Option<&StatefulSet> {
        self.0.sets.get(name)
    }
    pub(crate) fn policy(&self, name: &str) -> Option<&NetworkPolicy> {
        self.0.policies.get(name)
    }
}

impl Cache {
    pub(crate) fn ready(&self) -> bool {
        self.0.state.read().unwrap().ready()
    }

    pub(crate) fn snapshot(&self) -> Option<Snapshot<'_>> {
        let state = self.0.state.read().unwrap();
        state.ready().then_some(Snapshot(state))
    }

    /// The names of environments, also while a watch is behind: each of
    /// them is checked again before anything changes.
    pub(crate) fn environments_with(&self, matches: impl Fn(&Environment) -> bool) -> Vec<String> {
        let state = self.0.state.read().unwrap();
        let found = state.environments.iter().filter(|(_, cr)| matches(cr));
        found.map(|(name, _)| name.clone()).collect()
    }

    pub(crate) fn enqueue(&self, name: String) {
        self.0.state.write().unwrap().enqueue(name);
        self.0.work.notify_one();
    }

    pub(crate) async fn next(&self) -> String {
        loop {
            {
                let mut state = self.0.state.write().unwrap();
                if state.ready()
                    && let Some(name) = state.queue.pop_front()
                {
                    state.queued.remove(&name);
                    if !state.queue.is_empty() {
                        self.0.work.notify_one();
                    }
                    return name;
                }
            }
            self.0.work.notified().await;
        }
    }

    pub(crate) fn invalidate(&self, name: &str) {
        let mut state = self.0.state.write().unwrap();
        state.block(name.to_owned());
    }

    // Only called with an authoritative mutation response or a fresh GET.
    // Never use this to establish readiness or to refresh a watch lease.
    pub(crate) fn observe_local(&self, cr: &Environment) {
        let name = cr.name_any();
        let mut state = self.0.state.write().unwrap();
        let Some(version) = cr.resource_version().filter(|v| !v.is_empty()) else {
            state.block(name);
            return;
        };
        // A delayed API response must not bring back a CR whose deletion
        // was already delivered by the watch (including a relist).
        if let Some(seen) = &state.health[0].version
            && compare(&version, seen).is_some_and(|ordering| ordering.is_le())
        {
            return;
        }
        if let Some(old) = state.environments.get(&name) {
            match compare(
                &version,
                old.meta().resource_version.as_deref().unwrap_or_default(),
            ) {
                Some(std::cmp::Ordering::Greater) => {}
                Some(_) => return,
                None => {
                    // Opaque versions cannot be ordered. Wait for a consistent relist.
                    state.block(name);
                    return;
                }
            }
        }
        state.mutations += 1;
        state.blocked.remove(&name);
        state.local.insert(name.clone(), version);
        state.replace(name, Some(cr.clone()));
        self.0.work.notify_one();
    }

    pub(crate) fn metrics(&self) -> String {
        let state = self.0.state.read().unwrap();
        let prefix = "lightspeed_provider_kubernetes_cache";
        let mut out = String::new();
        writeln!(out, "{prefix}_ready {}", u8::from(state.ready())).unwrap();
        writeln!(out, "{prefix}_queue_depth {}", state.queue.len()).unwrap();
        let now = Instant::now();
        for (resource, health) in [
            "environments",
            "pods",
            "claims",
            "services",
            "statefulsets",
            "networkpolicies",
        ]
        .into_iter()
        .zip(&state.health)
        {
            for (metric, value) in [
                ("watch_ready", u64::from(health.fresh(now))),
                ("lists_total", health.lists),
                ("checkpoints_total", health.checkpoints),
                ("refreshes_total", health.refreshes),
                ("watch_bookmarks_total", health.bookmarks),
                ("watch_events_total", health.events),
                ("watch_errors_total", health.errors),
            ] {
                writeln!(out, "{prefix}_{metric}{{resource=\"{resource}\"}} {value}").unwrap();
            }
        }
        out
    }
}

// Compare decimal Kubernetes versions without truncating large revisions.
// For opaque versions equality is the only safe comparison.
fn compare(a: &str, b: &str) -> Option<std::cmp::Ordering> {
    if a == b {
        return Some(std::cmp::Ordering::Equal);
    }
    let decimal = |v: &str| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit());
    if !decimal(a) || !decimal(b) {
        return None;
    }
    let (a, b) = (a.trim_start_matches('0'), b.trim_start_matches('0'));
    Some(a.len().cmp(&b.len()).then_with(|| a.cmp(b)))
}
