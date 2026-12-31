//! Per-universe runtime state over shared deployment resources.
//!
//! One deployment (gateway + worker) serves many universes. Postgres rows,
//! object keys, and workflow ids are universe-scoped already; this module owns
//! the runtime side: a lazy registry that stamps out one `PgStore`,
//! `GatewayAgentApi`, and `ActivityState` per universe over the shared pool,
//! Temporal client, HTTP clients, and task queue.
//!
//! Registry lifecycle: states build on first touch, are stamped with a
//! last-used time on every touch, and are evicted opportunistically on the
//! next touch of any universe — after hours of idleness, or LRU-first beyond
//! a large cap. There is deliberately no background sweeper: with all HTTP
//! clients deployment-shared, a lingering idle state is only resolver
//! wrappers and a tool registry, so a fully quiet process holds nothing
//! worth a task. Eviction is safe because states hold no durable data:
//! in-flight work keeps its own `Arc` alive, and the next touch rebuilds
//! from the shared pool and clients.

use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, Mutex as StdMutex},
    time::{SystemTime, UNIX_EPOCH},
};

use credentials::{GitHubApiClient, HttpGitHubApiClient, HttpOAuthTokenClient, OAuthTokenClient};
use futures_util::StreamExt as _;
use llm_clients::{
    anthropic::messages as am,
    openai::{audio as oai_audio, completions as oai_completions, responses as oai},
};
use store_pg::PgStore;
use temporalio_client::Client;
use thiserror::Error;
use uuid::Uuid;

use crate::{
    agents::AgentApiSubagentRuntime,
    config::{DeploymentStores, TaskQueues},
    credential_vaults::CredentialVaults,
    environments::{gateway::EnvironmentGatewayClientConfig, signals::EnvironmentSignals},
    gateway::{GatewayAgentApi, service::ModelDiscoveryCache},
    worker::{ActivityState, AudioTranscoder},
};

/// Evict universe states idle longer than this. Rebuilds are cheap, so this
/// only needs to be long enough that busy tenants never churn.
const UNIVERSE_IDLE_EVICT_MS: u64 = 4 * 60 * 60 * 1000;

/// Universes the environment display sweep observes at once.
const DISPLAY_SWEEP_UNIVERSE_CONCURRENCY: usize = 16;

/// Hard cap on cached universe states, evicted LRU-first. Sized far above any
/// expected concurrently-active tenant count; the idle sweep does the real
/// work.
const UNIVERSE_CACHE_CAP: usize = 1024;

#[derive(Debug, Error)]
pub enum UniverseError {
    #[error("unknown universe: {universe_id}")]
    Unknown { universe_id: Uuid },

    #[error("universe runtime failure: {0}")]
    Runtime(#[from] anyhow::Error),
}

/// Deployment-scoped HTTP clients shared by every universe's runtime state.
/// All of these are universe-agnostic — per-universe behavior (stored keys,
/// secrets, credentials) comes from the resolver layers wrapped around them — so
/// constructing them once keeps the marginal cost of a cached universe near
/// zero. The model clients hold transport settings only (base URL,
/// organization, project, API version); every key comes from a vault.
pub struct DeploymentClients {
    pub(crate) openai: Arc<oai::Client>,
    pub(crate) openai_completions: Arc<oai_completions::Client>,
    pub(crate) openai_audio: Arc<oai_audio::Client>,
    /// Without providers. Each universe adds its own.
    pub(crate) model_caller: llm_runtime::calls::ModelCaller,
    pub(crate) anthropic: Arc<am::Client>,
    pub(crate) oauth_token: Arc<dyn OAuthTokenClient>,
    pub(crate) github: Arc<dyn GitHubApiClient>,
    pub(crate) audio_transcoder: Option<Arc<dyn AudioTranscoder>>,
}

impl DeploymentClients {
    pub fn from_env() -> anyhow::Result<Self> {
        let openai = Arc::new(
            oai::Client::new(oai::Config::from_env_transport())
                .map_err(|error| anyhow::anyhow!("construct OpenAI client: {error}"))?,
        );
        let openai_completions = Arc::new(
            oai_completions::Client::new(oai_completions::Config::from_env_transport())
                .map_err(|error| anyhow::anyhow!("construct OpenAI Completions client: {error}"))?,
        );
        let openai_audio = Arc::new(
            oai_audio::Client::new(oai_audio::Config::from_env_transport())
                .map_err(|error| anyhow::anyhow!("construct OpenAI audio client: {error}"))?,
        );
        let anthropic = Arc::new(
            am::Client::new(am::Config::from_env_transport())
                .map_err(|error| anyhow::anyhow!("construct Anthropic client: {error}"))?,
        );
        let oauth_metadata: Arc<dyn credentials::OAuthMetadataClient> = Arc::new(
            crate::worker::mcp::McpPrivateNetworkPolicy::from_env()
                .map_err(anyhow::Error::msg)?
                .oauth_http_client(),
        );
        let oauth_token: Arc<dyn OAuthTokenClient> = Arc::new(
            HttpOAuthTokenClient::new_with_mcp_http(oauth_metadata.clone())
                .map_err(|error| anyhow::anyhow!("construct oauth token client: {error}"))?,
        );
        let github: Arc<dyn GitHubApiClient> = Arc::new(
            HttpGitHubApiClient::new()
                .map_err(|error| anyhow::anyhow!("construct github api client: {error}"))?,
        );
        let model_caller = llm_runtime::calls::ModelCaller::new(Arc::new(
            llm_runtime::StaticModelProviders::new(),
        ))
        .map_err(|error| anyhow::anyhow!("construct the clients for model calls: {error}"))?;
        let audio_transcoder = crate::worker::default_audio_transcoder_from_env()?;
        Ok(Self {
            openai,
            openai_completions,
            openai_audio,
            model_caller,
            anthropic,
            oauth_token,
            github,
            audio_transcoder,
        })
    }
}

/// Everything the runtime holds for one universe: the universe-bound store,
/// the gateway service instance (also used by sub-agent spawns), and the
/// worker activity dependencies. Sub-agent children inherit the universe
/// because the sub-agent runtime wraps this universe's `api`.
pub struct UniverseState {
    pub universe_id: Uuid,
    pub store: Arc<PgStore>,
    pub api: Arc<GatewayAgentApi>,
    pub activities: Arc<ActivityState>,
}

struct UniverseEntry {
    state: Arc<UniverseState>,
    last_used_ms: u64,
    validated_at_ms: u64,
}

/// How often bot trigger Schedules are re-converged in the background.
pub const BOT_SCHEDULE_RECONCILE_INTERVAL: std::time::Duration =
    std::time::Duration::from_secs(10 * 60);

/// Lazy registry of existing active universes. Explicit deployment creation
/// and single-universe startup own provisioning; cache construction never inserts rows.
pub struct UniverseRuntime {
    client: Client,
    task_queues: TaskQueues,
    public_base_url: Option<String>,
    stores: DeploymentStores,
    clients: DeploymentClients,
    /// One broker per vault for the whole process, shared by every
    /// universe's gateway and worker state.
    vaults: Arc<CredentialVaults>,
    /// Model listings keyed by vault and provider, shared by every universe.
    model_discovery_cache: Arc<ModelDiscoveryCache>,
    /// Built-in model facts plus the deployment's catalog files, shared by
    /// every universe's gateway and worker.
    model_catalog: Arc<llm_catalog::ModelCatalog>,
    environment_gateway: EnvironmentGatewayClientConfig,
    environment_signals: Arc<EnvironmentSignals>,
    states: tokio::sync::Mutex<BTreeMap<Uuid, UniverseEntry>>,
    /// Gateway APIs bound to a shared vault, for the vault-addressed
    /// methods.
    vault_apis: StdMutex<HashMap<Uuid, Arc<GatewayAgentApi>>>,
}

impl UniverseRuntime {
    pub fn new(
        client: Client,
        task_queue: String,
        public_base_url: Option<String>,
        stores: DeploymentStores,
    ) -> anyhow::Result<Self> {
        Self::new_with_environment_gateway(
            client,
            task_queue,
            public_base_url,
            stores,
            Some(format!(
                "http://{}",
                crate::gateway::DEFAULT_ENVIRONMENT_GATEWAY_BIND
            )),
        )
    }

    /// A local environment listener supplies its own advertised URL. Processes
    /// without one use the configured remote environment gateway; public bot
    /// webhooks and environment traffic never share an inferred endpoint.
    pub fn new_with_environment_gateway(
        client: Client,
        task_queue: String,
        public_base_url: Option<String>,
        stores: DeploymentStores,
        environment_gateway_url: Option<String>,
    ) -> anyhow::Result<Self> {
        let environment_gateway =
            EnvironmentGatewayClientConfig::from_env(environment_gateway_url.as_deref())?;
        let clients = DeploymentClients::from_env()?;
        let vaults = Arc::new(CredentialVaults::from_deployment(&stores, &clients));
        Ok(Self {
            client,
            task_queues: TaskQueues::derived_from(task_queue),
            public_base_url,
            stores,
            clients,
            vaults,
            model_discovery_cache: ModelDiscoveryCache::shared(),
            model_catalog: llm_catalog::ModelCatalog::builtin(),
            environment_gateway,
            environment_signals: Arc::new(EnvironmentSignals::default()),
            states: tokio::sync::Mutex::new(BTreeMap::new()),
            vault_apis: StdMutex::new(HashMap::new()),
        })
    }

    /// Use explicit per-role task queues instead of the ones derived from
    /// the sessions queue.
    pub fn with_task_queues(mut self, task_queues: TaskQueues) -> Self {
        self.task_queues = task_queues;
        self
    }

    /// Use a model catalog with the deployment's files; the built-in data
    /// alone by default.
    pub fn with_model_catalog(mut self, catalog: Arc<llm_catalog::ModelCatalog>) -> Self {
        self.model_catalog = catalog;
        self
    }

    /// The model catalog every universe's gateway and worker use.
    pub fn model_catalog(&self) -> &Arc<llm_catalog::ModelCatalog> {
        &self.model_catalog
    }

    /// The sessions task queue.
    pub fn task_queue(&self) -> &str {
        &self.task_queues.sessions
    }

    pub fn task_queues(&self) -> &TaskQueues {
        &self.task_queues
    }

    pub fn stores(&self) -> &DeploymentStores {
        &self.stores
    }

    pub fn client(&self) -> &Client {
        &self.client
    }

    pub fn environment_gateway(&self) -> &EnvironmentGatewayClientConfig {
        &self.environment_gateway
    }

    /// Reach machines through this gateway instead of the configured one.
    pub fn with_environment_gateway(mut self, gateway: EnvironmentGatewayClientConfig) -> Self {
        self.environment_gateway = gateway;
        self
    }

    pub fn with_external_environments(mut self, allowed: bool) -> Self {
        self.environment_gateway.allow_external_environments = allowed;
        self
    }

    /// This process's environment signals, shared by every universe's API.
    pub fn environment_signals(&self) -> &Arc<EnvironmentSignals> {
        &self.environment_signals
    }

    /// The deployment's credential vaults.
    pub fn vaults(&self) -> &Arc<CredentialVaults> {
        &self.vaults
    }

    /// A gateway API whose provider and credential methods act on a shared
    /// vault, built once per vault over the shared clients. Its store is
    /// bound to no universe: only the bodies behind the vault-addressed
    /// methods are meant to be called on it.
    pub(crate) fn vault_api(&self, vault_id: Uuid) -> Arc<GatewayAgentApi> {
        let mut apis = self
            .vault_apis
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        apis.entry(vault_id)
            .or_insert_with(|| Arc::new(self.api_builder(self.vaults.store(vault_id)).build()))
            .clone()
    }

    /// Forget what this process built for a shared vault that is gone.
    pub(crate) fn evict_vault(&self, vault_id: Uuid) {
        self.vault_apis
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&vault_id);
        self.forget_vault(vault_id);
    }

    /// Drop the vault's bundle and the model listings made through it. For
    /// a universe's own vault this is the universe id.
    fn forget_vault(&self, vault_id: Uuid) {
        self.vaults.evict(vault_id);
        self.model_discovery_cache.evict_vault(vault_id);
    }

    /// Drop the universe's cached runtime state (operator purge). In-flight
    /// work holding an `Arc` finishes on the old state; nothing durable is
    /// lost because states hold no durable data.
    pub async fn evict(&self, universe_id: Uuid) {
        self.states.lock().await.remove(&universe_id);
        // The universe's own vault has its id.
        self.forget_vault(universe_id);
        self.stores.evict_universe_blobs(universe_id);
        self.environment_signals.revoke_universe(universe_id);
    }

    /// Lossy change hints accelerate eviction; cache validation is the fallback.
    pub async fn run_universe_invalidations(self: Arc<Self>) {
        let mut changes = self.stores.changes().subscribe_all();
        loop {
            match changes.recv().await {
                Ok(Some(change)) if change.kind == store_pg::changes::ChangeKind::Universe => {
                    self.evict(change.universe).await
                }
                Ok(Some(_)) => {}
                Ok(None) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                    let ids: Vec<_> = self.states.lock().await.keys().copied().collect();
                    for id in ids {
                        if matches!(
                            store_pg::universe_exists(self.stores.pool(), id).await,
                            Ok(false)
                        ) {
                            self.evict(id).await;
                        }
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    }

    pub async fn state_for(&self, universe_id: Uuid) -> Result<Arc<UniverseState>, UniverseError> {
        let now_ms = now_ms();
        let mut states = self.states.lock().await;
        if states
            .get(&universe_id)
            .is_some_and(|entry| now_ms.saturating_sub(entry.validated_at_ms) >= 30_000)
        {
            if !store_pg::universe_exists(self.stores.pool(), universe_id)
                .await
                .map_err(|error| UniverseError::Runtime(error.into()))?
            {
                states.remove(&universe_id);
                self.forget_vault(universe_id);
                return Err(UniverseError::Unknown { universe_id });
            }
            if let Some(entry) = states.get_mut(&universe_id) {
                entry.validated_at_ms = now_ms;
            }
        }
        if let Some(entry) = states.get_mut(&universe_id) {
            entry.last_used_ms = now_ms;
            let state = entry.state.clone();
            for evicted in evict_universe_states(&mut states, now_ms, universe_id) {
                self.forget_vault(evicted);
            }
            return Ok(state);
        }
        let exists = store_pg::universe_exists(self.stores.pool(), universe_id)
            .await
            .map_err(|error| UniverseError::Runtime(error.into()))?;
        if !exists {
            return Err(UniverseError::Unknown { universe_id });
        }
        let state = Arc::new(self.build_state(universe_id).await?);
        states.insert(
            universe_id,
            UniverseEntry {
                state: state.clone(),
                last_used_ms: now_ms,
                validated_at_ms: now_ms,
            },
        );
        for evicted in evict_universe_states(&mut states, now_ms, universe_id) {
            self.forget_vault(evicted);
        }
        Ok(state)
    }

    /// Run the lifecycle and display loops under independent deployment
    /// leadership locks. Provider calls remain idempotent per owner.
    pub async fn run_environment_reconciler(self: Arc<Self>) {
        tokio::join!(
            crate::gateway::replica::run_as_leader(
                self.stores.pool(),
                store_pg::RuntimeLoop::EnvironmentLifecycle,
                || self.clone().run_environment_work_loop(),
            ),
            crate::gateway::replica::run_as_leader(
                self.stores.pool(),
                store_pg::RuntimeLoop::EnvironmentDisplaySweep,
                || self.clone().run_environment_display_loop(),
            ),
        );
    }

    /// Every [`WORK_TICK`](crate::environments::lifecycle::WORK_TICK), or at
    /// once when nudged: start a work pass for every universe and provider
    /// with due provisioning or closing rows and no pass in flight. Passes
    /// run as their own tasks, so a slow provider never delays another
    /// provider's or universe's rows.
    async fn run_environment_work_loop(self: Arc<Self>) {
        use crate::environments::lifecycle::{ProviderWork, WORK_TICK, clock_ms};
        use store_pg::changes::{ChangeKind, gather, next_change_of};
        let mut interval = tokio::time::interval(WORK_TICK);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let work = ProviderWork::default();
        let _cancel_work = work.cancel_on_drop();
        let mut changes = self.stores.changes().subscribe_all();
        let mut failures = crate::gateway::ReconcileFailureLog::default();
        loop {
            tokio::select! {
                _ = interval.tick() => {}
                _ = self.environment_signals.work_nudged() => {}
                () = next_change_of(ChangeKind::Environment, &mut changes) => gather(&mut changes).await,
            }
            let now = clock_ms();
            let universe_ids = match store_pg::list_universes_with_environment_work(
                self.stores.pool(),
                now,
            )
            .await
            {
                Ok(ids) => ids,
                Err(error) => {
                    tracing::warn!(target: "temporal_runtime", %error, "environment reconciler scan failed");
                    continue;
                }
            };
            for universe_id in universe_ids {
                let state = match self.build_state(universe_id).await {
                    Ok(state) => state,
                    Err(error) => {
                        tracing::warn!(target: "temporal_runtime", %universe_id, %error, "environment reconciler could not resolve universe");
                        continue;
                    }
                };
                match state
                    .api
                    .environment_service()
                    .start_environment_work(now, &work)
                    .await
                {
                    Ok(_) => failures.succeeded(universe_id),
                    Err(error) => failures.failed(universe_id, &error),
                }
            }
        }
    }

    /// Every [`DISPLAY_SWEEP_INTERVAL`](crate::environments::lifecycle::DISPLAY_SWEEP_INTERVAL):
    /// observe the open provisioned environments of every universe.
    async fn run_environment_display_loop(self: Arc<Self>) {
        use crate::environments::lifecycle::{DISPLAY_SWEEP_INTERVAL, clock_ms};
        let mut interval = tokio::time::interval(DISPLAY_SWEEP_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut failures = crate::gateway::ReconcileFailureLog::default();
        loop {
            interval.tick().await;
            let now = clock_ms();
            match store_pg::list_universes_with_open_provisioned_environments(self.stores.pool())
                .await
            {
                Ok(universe_ids) => {
                    // Universes are observed concurrently, so one slow
                    // provider never holds up the others.
                    let swept = futures_util::stream::iter(universe_ids)
                        .map(|universe_id| {
                            let runtime = self.clone();
                            async move {
                                let result = match runtime.state_for(universe_id).await {
                                    Ok(state) => {
                                        state.api.environment_service().run_display_sweep(now).await
                                    }
                                    Err(error) => {
                                        tracing::warn!(target: "temporal_runtime", %universe_id, %error, "environment display sweep could not resolve universe");
                                        return None;
                                    }
                                };
                                Some((universe_id, result))
                            }
                        })
                        .buffer_unordered(DISPLAY_SWEEP_UNIVERSE_CONCURRENCY)
                        .collect::<Vec<_>>()
                        .await;
                    for (universe_id, result) in swept.into_iter().flatten() {
                        match result {
                            Ok(_) => failures.succeeded(universe_id),
                            Err(error) => failures.failed(universe_id, &error),
                        }
                    }
                }
                Err(error) => {
                    tracing::warn!(target: "temporal_runtime", %error, "environment display sweep scan failed");
                }
            }
        }
    }

    /// Converge every bot trigger Schedule of every universe at boot and
    /// on a slow sweep afterwards. Trigger writes reconcile synchronously;
    /// this pass repairs what a crash between the row and the Schedule left
    /// behind.
    pub async fn run_bot_schedule_reconciler(self: Arc<Self>) {
        let mut interval = tokio::time::interval(BOT_SCHEDULE_RECONCILE_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut failures = crate::gateway::ReconcileFailureLog::default();
        loop {
            interval.tick().await;
            let universes = match store_pg::list_universes(self.stores.pool()).await {
                Ok(universes) => universes,
                Err(error) => {
                    tracing::warn!(target: "temporal_runtime", %error, "bot schedule reconciler scan failed");
                    continue;
                }
            };
            for (universe_id, _handle) in universes {
                let state = match self.state_for(universe_id).await {
                    Ok(state) => state,
                    Err(error) => {
                        tracing::warn!(target: "temporal_runtime", %universe_id, %error, "bot schedule reconciler could not resolve universe");
                        continue;
                    }
                };
                match state.api.reconcile_bot_schedules_once().await {
                    Ok(_) => failures.succeeded(universe_id),
                    Err(error) => failures.failed(universe_id, &error),
                }
            }
        }
    }

    pub(crate) async fn build_state(
        &self,
        universe_id: Uuid,
    ) -> Result<UniverseState, UniverseError> {
        let store = self.stores.store_for(universe_id);
        let api = Arc::new(self.api_builder(store.clone()).build());
        let subagent_runtime = Arc::new(AgentApiSubagentRuntime::new(api.clone()));
        let activities = Arc::new(
            ActivityState::from_pg_store_with_shared_clients(
                store.clone(),
                Some(subagent_runtime),
                &self.clients,
                self.vaults.clone(),
                self.client.clone(),
                self.environment_gateway.clone(),
            )?
            .with_code_task_queue(self.task_queues.code.clone())
            .with_model_discovery(api.model_discovery())
            .with_model_calls(api.model_calls()),
        );
        Ok(UniverseState {
            universe_id,
            store,
            api,
            activities,
        })
    }

    /// A gateway API over `store` with the deployment's shared clients,
    /// vaults and model listings.
    fn api_builder(&self, store: Arc<PgStore>) -> crate::gateway::GatewayAgentApiBuilder {
        let api = GatewayAgentApi::builder(self.client.clone(), store)
            .with_task_queue(self.task_queues.sessions.clone())
            .with_bot_task_queue(self.task_queues.bots.clone())
            .with_code_task_queue(self.task_queues.code.clone())
            .with_oauth_token_client(self.clients.oauth_token.clone())
            .with_github_api_client(self.clients.github.clone())
            .with_model_discovery_clients(
                self.clients.openai.clone(),
                self.clients.anthropic.clone(),
            )
            .with_model_caller(self.clients.model_caller.clone())
            .with_audio(
                self.clients.openai_audio.clone(),
                self.clients.audio_transcoder.clone(),
            )
            .with_credential_vaults(self.vaults.clone())
            .with_model_discovery_cache(self.model_discovery_cache.clone())
            .with_model_catalog(self.model_catalog.clone())
            .with_environment_gateway(self.environment_gateway.clone())
            .with_environment_signals(self.environment_signals.clone());
        match &self.public_base_url {
            Some(public_base_url) => api.with_public_base_url(public_base_url.clone()),
            None => api,
        }
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}

/// Evict idle and over-cap universe states, returning the universes evicted
/// so the caller can let go of what it caches per universe beside them.
fn evict_universe_states(
    states: &mut BTreeMap<Uuid, UniverseEntry>,
    now_ms: u64,
    just_used: Uuid,
) -> Vec<Uuid> {
    let last_used = states
        .iter()
        .map(|(universe_id, entry)| (*universe_id, entry.last_used_ms))
        .collect::<BTreeMap<_, _>>();
    let evicted = plan_universe_evictions(
        &last_used,
        now_ms,
        UNIVERSE_IDLE_EVICT_MS,
        UNIVERSE_CACHE_CAP,
        just_used,
    );
    for universe_id in &evicted {
        states.remove(universe_id);
        tracing::debug!(
            target: "temporal_runtime",
            universe_id = %universe_id,
            "evicted idle universe state"
        );
    }
    evicted
}

/// Pure eviction plan over last-used timestamps: drop everything idle longer
/// than `idle_ms`, then drop LRU-first down to `cap`. `just_used` (the entry
/// the current call touched) is never evicted.
fn plan_universe_evictions(
    last_used: &BTreeMap<Uuid, u64>,
    now_ms: u64,
    idle_ms: u64,
    cap: usize,
    just_used: Uuid,
) -> Vec<Uuid> {
    let mut evict = Vec::new();
    let mut remaining = Vec::new();
    for (&universe_id, &used_ms) in last_used {
        if universe_id == just_used {
            continue;
        }
        if now_ms.saturating_sub(used_ms) > idle_ms {
            evict.push(universe_id);
        } else {
            remaining.push((used_ms, universe_id));
        }
    }
    let kept = remaining.len() + 1; // + the just-used entry
    if kept > cap {
        remaining.sort_unstable();
        evict.extend(
            remaining
                .iter()
                .take(kept - cap)
                .map(|(_, universe_id)| *universe_id),
        );
    }
    evict
}

#[cfg(test)]
mod tests {
    use super::*;

    fn uuid(n: u128) -> Uuid {
        Uuid::from_u128(n)
    }

    #[test]
    fn idle_entries_are_evicted_but_never_the_just_used_one() {
        let now = 10_000_000;
        let idle = 1_000;
        let last_used = BTreeMap::from([
            (uuid(1), now - 5_000), // idle
            (uuid(2), now - 500),   // fresh
            (uuid(3), now - 5_000), // idle but just used
        ]);
        let evicted = plan_universe_evictions(&last_used, now, idle, 100, uuid(3));
        assert_eq!(evicted, vec![uuid(1)]);
    }

    #[test]
    fn over_cap_evicts_lru_first() {
        let now = 10_000_000;
        let last_used = BTreeMap::from([
            (uuid(1), now - 40), // oldest
            (uuid(2), now - 30),
            (uuid(3), now - 20),
            (uuid(4), now - 10), // just used
        ]);
        let evicted = plan_universe_evictions(&last_used, now, u64::MAX, 2, uuid(4));
        assert_eq!(evicted, vec![uuid(1), uuid(2)]);
    }

    #[test]
    fn under_cap_and_fresh_evicts_nothing() {
        let now = 10_000_000;
        let last_used = BTreeMap::from([(uuid(1), now - 10), (uuid(2), now)]);
        assert!(plan_universe_evictions(&last_used, now, 1_000, 100, uuid(2)).is_empty());
    }
}
