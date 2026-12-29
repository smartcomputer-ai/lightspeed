use std::{
    collections::{BTreeSet, HashMap},
    time::Duration,
};

use anyhow::{Context, Result};
use futures_util::{StreamExt, stream::FuturesUnordered};
use tokio::time::{Instant, sleep, sleep_until};

use super::ephemeral_change;
use crate::{Kubernetes, persistent::Live, pod};

const SWEEP_INTERVAL: Duration = Duration::from_secs(15 * 60);
const WORKERS: usize = 8;

// A watch event supersedes any timer for that key. Keep at most one timer
// per environment, including during a prolonged API outage.
#[derive(Default)]
struct Timers {
    ordered: BTreeSet<(Instant, String)>,
    by_name: HashMap<String, Instant>,
}

impl Timers {
    fn cancel(&mut self, name: &str) {
        if let Some(at) = self.by_name.remove(name) {
            self.ordered.remove(&(at, name.into()));
        }
    }

    fn set(&mut self, name: String, at: Instant) {
        self.cancel(&name);
        self.by_name.insert(name.clone(), at);
        self.ordered.insert((at, name));
    }

    async fn next(&mut self) -> String {
        let Some((at, _)) = self.ordered.first() else {
            return std::future::pending().await;
        };
        sleep_until(*at).await;
        let (_, name) = self.ordered.pop_first().expect("timer present");
        self.by_name.remove(&name);
        name
    }
}

impl Kubernetes {
    pub async fn run(&self) {
        tokio::select! {
            _ = self.cache.run(self) => {},
            _ = self.events() => {},
            _ = self.safety_sweeps() => {},
            _ = self.follow_names() => {},
        }
    }

    async fn safety_sweeps(&self) {
        loop {
            // The initial watch lists already enqueue every environment.
            sleep(SWEEP_INTERVAL).await;
            if let Err(error) = self.sweep().await {
                eprintln!("workload safety sweep failed: {error:#}");
            }
        }
    }

    pub(crate) async fn events(&self) {
        let mut timers = Timers::default();
        let mut jobs = FuturesUnordered::new();
        let mut active = HashMap::new();
        let mut retries = HashMap::new();
        loop {
            tokio::select! {
                name = self.cache.next(), if jobs.len() < WORKERS => {
                    // Coalesce events arriving during a mutation into one fresh pass.
                    if let Some(dirty) = active.get_mut(&name) {
                        *dirty = true;
                        continue;
                    }
                    timers.cancel(&name);
                    active.insert(name.clone(), false);
                    jobs.push(async move {
                        let result = self.reconcile_event(&name).await;
                        (name, result)
                    });
                }
                Some((name, result)) = jobs.next(), if !jobs.is_empty() => {
                    let dirty = active.remove(&name).unwrap_or_default();
                    match result {
                        Ok(deadline) => {
                            retries.remove(&name);
                            if dirty {
                                self.cache.enqueue(name);
                            } else if let Some(at) = deadline {
                                timers.set(name, at);
                            }
                        }
                        Err(error) => {
                            let delay = retries.entry(name.clone()).or_insert(Duration::from_secs(1));
                            eprintln!("reconcile {name} failed, retrying in {delay:?}: {error:#}");
                            timers.set(name, Instant::now() + *delay);
                            *delay = (*delay * 2).min(Duration::from_secs(60));
                        }
                    }
                }
                name = timers.next() => self.cache.enqueue(name),
            }
        }
    }

    pub(crate) async fn reconcile_event(&self, name: &str) -> Result<Option<Instant>> {
        let (change, deadline) = self.plan(name)?;
        if change {
            self.reconcile_live(name).await?;
        }
        Ok(deadline)
    }

    // Drop the snapshot guard before waiting for a lock or calling Kubernetes.
    fn plan(&self, name: &str) -> Result<(bool, Option<Instant>)> {
        let snapshot = self.cache.snapshot().context("watch cache unavailable")?;
        let Some(cr) = snapshot.raw_environment(name) else {
            return Ok((false, None));
        };
        if cr.metadata.deletion_timestamp.is_some() {
            return Ok((true, None));
        }
        let child = pod::pod_name(cr.metadata.uid.as_deref().context("missing CR UID")?);
        let status = cr.status.clone().unwrap_or_default();
        let persistent = cr.spec.template.workspace.is_some();
        let deadline = if status.failure.is_some() || (persistent && status.pod_uid.is_some()) {
            None
        } else {
            pod::startup_delay(cr).map(|delay| Instant::now() + delay)
        };
        let differs = self.policy_differs(cr, snapshot.policy(&child));
        let change = if persistent {
            let live = Live {
                claim: snapshot.claim(&child).cloned(),
                service: snapshot.service(&child).cloned(),
                set: snapshot.set(&child).cloned(),
                pod: snapshot.pod(&format!("{child}-0")).cloned(),
            };
            live.needs_change(cr, &status)
        } else {
            ephemeral_change(cr, snapshot.pod(&child))
        };
        Ok((change || differs, deadline))
    }
}
