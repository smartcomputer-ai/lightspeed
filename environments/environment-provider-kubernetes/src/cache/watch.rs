use std::{cmp::Ordering, fmt::Debug};

use anyhow::{Context, Result, ensure};
use futures_util::StreamExt;
use kube::{
    Api,
    api::{ListParams, WatchEvent, WatchParams},
};
use serde::de::DeserializeOwned;
use tokio::time::{sleep, sleep_until, timeout};

use super::*;
use crate::{
    Kubernetes,
    resource::{MANAGED_BY, MANAGER},
};

// Rotate just before server expiry, allowing the final progress bookmark.
const WATCH_SECONDS: u32 = 12;
const REFRESH: Duration = Duration::from_secs(WATCH_SECONDS as u64 - 1);
const OPEN_TIMEOUT: Duration = Duration::from_secs(8);
const MIN_BACKOFF: Duration = Duration::from_millis(250);
const MAX_BACKOFF: Duration = Duration::from_secs(15);

pub(super) trait Cached:
    Resource + Clone + Debug + DeserializeOwned + Send + Sync + 'static
{
    const INDEX: usize;
    fn objects(state: &mut State) -> &mut HashMap<String, Self>;
}

macro_rules! resource {
    ($kind:ty, $index:literal, $field:ident) => {
        impl Cached for $kind {
            const INDEX: usize = $index;
            fn objects(state: &mut State) -> &mut HashMap<String, Self> {
                &mut state.$field
            }
        }
    };
}

resource!(Environment, 0, environments);
resource!(Pod, 1, pods);
resource!(Claim, 2, claims);
resource!(Service, 3, services);
resource!(StatefulSet, 4, sets);
resource!(NetworkPolicy, 5, policies);

impl State {
    pub(super) fn replace<K: Cached>(&mut self, name: String, new: Option<K>) {
        let old = K::objects(self).remove(&name);
        if K::INDEX == Environment::INDEX {
            if let Some(uid) = old.and_then(|cr| cr.uid()) {
                self.owners.remove(&uid);
            }
            if let Some(uid) = new.as_ref().and_then(ResourceExt::uid) {
                self.owners.insert(uid, name.clone());
            }
            self.enqueue(name.clone());
        } else {
            // Changes to labels or owner references affect the former owner too.
            for child in old.iter().chain(new.iter()) {
                if let Some(owner) = self.child_owner(child) {
                    self.enqueue(owner);
                }
            }
        }
        if let Some(mut value) = new {
            value.meta_mut().managed_fields = None;
            K::objects(self).insert(name, value);
        }
    }

    pub(super) fn install<K: Cached>(&mut self, items: HashMap<String, K>, started: Instant) {
        if K::INDEX == Environment::INDEX {
            self.local.clear();
            self.blocked.clear();
        }
        let removed = K::objects(self)
            .keys()
            .filter(|name| !items.contains_key(*name))
            .cloned()
            .collect::<Vec<_>>();
        for name in removed {
            self.replace::<K>(name, None);
        }
        for (name, value) in items {
            if K::objects(self).get(&name).is_none_or(|old| {
                old.meta().uid != value.meta().uid
                    || old.meta().resource_version != value.meta().resource_version
            }) {
                self.replace(name, Some(value));
            }
        }
        let health = &mut self.health[K::INDEX];
        health.listed = Some(started);
        health.lists += 1;
    }

    pub(super) fn event<K: Cached>(&mut self, value: K, deleted: bool) -> Result<()> {
        let (name, uid, version) = identity(&value)?;
        let health = &mut self.health[K::INDEX];
        if let Some(last) = &health.version
            && compare(version, last) == Some(Ordering::Less)
        {
            return Ok(());
        }
        health.events += 1;
        health.version = Some(version.to_owned());
        if K::INDEX == Environment::INDEX
            && let Some(local) = self.local.get(name)
        {
            match compare(version, local) {
                Some(Ordering::Less) => return Ok(()),
                Some(_) => {
                    self.local.remove(name);
                }
                None => anyhow::bail!("incomparable versions after local write"),
            }
        }
        if let Some(old) = K::objects(self).get(name) {
            if deleted && old.meta().uid.as_deref() != Some(uid) {
                return Ok(());
            }
            if !deleted
                && old.meta().uid == value.meta().uid
                && old.meta().resource_version == value.meta().resource_version
            {
                return Ok(());
            }
        } else if deleted {
            return Ok(());
        }
        self.replace(name.to_owned(), (!deleted).then_some(value));
        Ok(())
    }
}

fn identity<K: Cached>(value: &K) -> Result<(&str, &str, &str)> {
    let meta = value.meta();
    let required = |field: &Option<String>| field.as_deref().is_some_and(|s| !s.is_empty());
    ensure!(
        required(&meta.name) && required(&meta.uid) && required(&meta.resource_version),
        "missing object identity"
    );
    Ok((
        meta.name.as_deref().unwrap(),
        meta.uid.as_deref().unwrap(),
        meta.resource_version.as_deref().unwrap(),
    ))
}

type Events<K> = futures_util::stream::BoxStream<'static, kube::Result<WatchEvent<K>>>;

fn revision(version: Option<String>) -> Result<String> {
    version
        .filter(|v| !v.is_empty() && v != "0")
        .context("missing resource version")
}

fn selection() -> ListParams {
    ListParams::default().labels(&format!("{MANAGED_BY}={MANAGER}"))
}

// Only install a complete, single-revision snapshot. An expired continuation
// token or inconsistent page discards the entire partial result.
async fn inventory<K: Cached>(api: &Api<K>) -> Result<(HashMap<String, K>, String)> {
    let mut params = selection().limit(500);
    let mut objects = HashMap::new();
    let mut first = None;
    loop {
        let list = api.list(&params).await?;
        let version = revision(list.metadata.resource_version)?;
        ensure!(
            first.as_ref().is_none_or(|v| v == &version),
            "list revision changed across pages"
        );
        for mut object in list.items {
            object.meta_mut().managed_fields = None;
            let (name, _, _) = identity(&object)?;
            ensure!(
                objects.insert(name.to_owned(), object).is_none(),
                "duplicate object name"
            );
        }
        let Some(token) = list.metadata.continue_.filter(|v| !v.is_empty()) else {
            return Ok((objects, version));
        };
        first = Some(version);
        params = params.continue_token(&token);
    }
}

async fn open<K: Cached>(api: &Api<K>, version: &str) -> Result<Events<K>> {
    let params = WatchParams::default()
        .labels(&format!("{MANAGED_BY}={MANAGER}"))
        .timeout(WATCH_SECONDS);
    Ok(api.watch(&params, version).await?.boxed())
}

impl Cache {
    pub(crate) async fn run(&self, backend: &Kubernetes) {
        // Cancellation drops all six streams. No detached tasks may keep
        // claiming readiness after the owner has stopped.
        struct Running<'a>(&'a Inner);
        impl Drop for Running<'_> {
            fn drop(&mut self) {
                for h in &mut self.0.state.write().unwrap().health {
                    h.listed = None;
                }
            }
        }
        let _running = Running(&self.0);
        tokio::join!(
            self.watch(&backend.environments),
            self.watch(&backend.pods),
            self.watch(&backend.claims),
            self.watch(&backend.services),
            self.watch(&backend.sets),
            self.watch(&backend.policies),
        );
    }

    async fn watch<K: Cached>(&self, api: &Api<K>) {
        let mut backoff = MIN_BACKOFF;
        loop {
            let since = Instant::now();
            let result = self.follow(api).await;
            {
                let mut state = self.0.state.write().unwrap();
                let health = &mut state.health[K::INDEX];
                health.listed = None;
                health.errors += 1;
            }
            if since.elapsed() >= REFRESH {
                backoff = MIN_BACKOFF;
            }
            if let Err(error) = result {
                eprintln!(
                    "{} watch unavailable, relisting in {backoff:?}: {error}",
                    std::any::type_name::<K>()
                );
            }
            sleep(backoff).await;
            backoff = (backoff * 2).min(MAX_BACKOFF);
        }
    }

    // Continue reading the active stream during metadata and replacement
    // requests so disconnects are observed and a slow list cannot undo events.
    async fn during<K: Cached, T>(
        &self,
        stream: &mut Events<K>,
        request: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        let request = timeout(OPEN_TIMEOUT, request);
        tokio::pin!(request);
        loop {
            tokio::select! {
                biased;
                result = &mut request => return result?,
                result = self.receive(stream) => result?,
            }
        }
    }

    async fn follow<K: Cached>(&self, api: &Api<K>) -> Result<()> {
        let mut current: Option<Events<K>> = None;
        loop {
            let started = Instant::now();
            let (mutations, events_before) = {
                let state = self.0.state.read().unwrap();
                (state.mutations, state.health[K::INDEX].events)
            };
            let sync = async {
                let (items, version) = inventory(api).await?;
                let stream = open(api, &version).await?;
                Ok((items, version, stream))
            };
            let (items, version, mut stream) = match current.as_mut() {
                Some(active) => self.during(active, sync).await?,
                None => timeout(OPEN_TIMEOUT, sync).await??,
            };
            let installed = {
                let mut state = self.0.state.write().unwrap();
                let health = &state.health[K::INDEX];
                let overtaken = match health
                    .version
                    .as_ref()
                    .and_then(|seen| compare(&version, seen))
                {
                    Some(ordering) => ordering.is_lt(),
                    None => events_before != health.events,
                };
                if overtaken || (K::INDEX == Environment::INDEX && mutations != state.mutations) {
                    ensure!(
                        current.is_some() && health.fresh(Instant::now()),
                        "list superseded during sync"
                    );
                    false
                } else {
                    state.install(items, started);
                    state.health[K::INDEX].version = Some(version);
                    self.0.work.notify_one();
                    true
                }
            };
            if !installed {
                drop(stream);
                self.during(current.as_mut().unwrap(), async {
                    sleep(MIN_BACKOFF).await;
                    Ok(())
                })
                .await?;
                continue;
            }
            drop(current.take());
            while let Some(cursor) = self.checkpoint(api, &mut stream).await? {
                // Start exactly after the applied cursor, never from a metadata
                // list RV. Overlapping delivery is deduplicated by resourceVersion.
                // Only overlap when duplicate revisions can be ordered.
                if !cursor.bytes().all(|b| b.is_ascii_digit()) {
                    break;
                }
                stream = self.during(&mut stream, open(api, &cursor)).await?;
            }
            current = Some(stream);
        }
    }

    async fn checkpoint<K: Cached>(
        &self,
        api: &Api<K>,
        stream: &mut Events<K>,
    ) -> Result<Option<String>> {
        let start = Instant::now();
        let (generation, frames) = {
            let state = self.0.state.read().unwrap();
            let h = &state.health[K::INDEX];
            (state.mutations, h.events + h.bookmarks)
        };
        let goal = self
            .during(stream, async {
                revision(
                    api.list_metadata(&selection().limit(1))
                        .await?
                        .metadata
                        .resource_version,
                )
            })
            .await?;
        self.0.state.write().unwrap().health[K::INDEX].checkpoints += 1;
        let renew = sleep_until(start + REFRESH);
        tokio::pin!(renew);
        let mut confirmed = false;
        loop {
            if !confirmed {
                let mut state = self.0.state.write().unwrap();
                let h = &mut state.health[K::INDEX];
                ensure!(h.fresh(Instant::now()), "watch freshness expired");
                if h.events + h.bookmarks > frames
                    && h.version
                        .as_ref()
                        .and_then(|rv| compare(rv, &goal))
                        .is_some_and(|o| o.is_ge())
                {
                    h.listed = Some(start);
                    h.refreshes += 1;
                    confirmed = true;
                    if K::INDEX == Environment::INDEX {
                        // Only release closes known before this consistent read.
                        state.blocked.retain(|_, serial| *serial > generation);
                    }
                }
            }
            tokio::select! {
                biased;
                _ = &mut renew => {
                    let state = self.0.state.read().unwrap();
                    let h = &state.health[K::INDEX];
                    ensure!(h.fresh(Instant::now()), "watch freshness expired");
                    return Ok(if confirmed { h.version.clone() } else { None });
                }
                result = self.receive(stream) => result?,
            }
        }
    }

    async fn receive<K: Cached>(&self, stream: &mut Events<K>) -> Result<()> {
        let event = stream.next().await.context("watch disconnected")??;
        let deleted = matches!(event, WatchEvent::Deleted(_));
        match event {
            WatchEvent::Bookmark(bookmark) => {
                let rv = revision(Some(bookmark.metadata.resource_version))?;
                let mut state = self.0.state.write().unwrap();
                let h = &mut state.health[K::INDEX];
                if h.version
                    .as_ref()
                    .is_none_or(|old| compare(&rv, old) != Some(Ordering::Less))
                {
                    h.bookmarks += 1;
                    h.version = Some(rv);
                }
                Ok(())
            }
            WatchEvent::Error(status) => anyhow::bail!("watch error {}", status.code),
            WatchEvent::Added(value) | WatchEvent::Modified(value) | WatchEvent::Deleted(value) => {
                self.0.state.write().unwrap().event(value, deleted)?;
                self.0.work.notify_one();
                Ok(())
            }
        }
    }
}
