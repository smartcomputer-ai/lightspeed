use std::{
    collections::HashMap,
    future::Future,
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use futures_util::future::join_all;
use llm_catalog::{ModelCatalog, ModelFacts, ResolvedModel};
use llm_clients::{LlmApiError, anthropic::messages as anthropic, openai::responses as openai};
use llm_runtime::provider_keys::{ProviderKeyError, ResolvedModelProvider};
use uuid::Uuid;

use super::*;
use crate::credential_vaults::{UniverseModelProviders, VaultDirectory};

mod reported;
pub(crate) mod views;

const OPENAI_PROVIDER_ID: &str = "openai";
const ANTHROPIC_PROVIDER_ID: &str = "anthropic";
const OPENAI_RESPONSES_API_KIND: &str = "openai:responses";
const OPENAI_COMPLETIONS_API_KIND: &str = "openai:completions";
const OPENAI_AUDIO_API_KIND: &str = "openai:audio-transcriptions";
const ANTHROPIC_MESSAGES_API_KIND: &str = "anthropic:messages";
const OPENAI_API_KINDS: &[&str] = &[
    OPENAI_RESPONSES_API_KIND,
    OPENAI_COMPLETIONS_API_KIND,
    OPENAI_AUDIO_API_KIND,
];
const MODEL_DISCOVERY_TIMEOUT: Duration = Duration::from_secs(15);
/// How old a listing pickers are shown.
const MODEL_DISCOVERY_CACHE_TTL: Duration = Duration::from_secs(10);
/// How old a listing run preparation reads model facts from. Longer than the
/// pickers' so a busy session on a provider with a large list (OpenRouter)
/// does not fetch it for every run.
pub(crate) const MODEL_FACTS_MAX_AGE: Duration = Duration::from_secs(10 * 60);
const MODEL_DISCOVERY_FAILURE_CACHE_TTL: Duration = Duration::from_secs(2);

/// The model-discovery route set of one universe. Which models exist is what
/// each provider lists; the model catalog adds facts and policy to them and
/// never adds a model. Each provider is listed through the vault of the
/// universe's list that serves it, and the result is cached for that vault,
/// so universes that share a vault share its listing.
pub(crate) struct ModelDiscoveryService {
    openai: Arc<openai::Client>,
    anthropic: Arc<anthropic::Client>,
    universe_id: Uuid,
    vaults: Arc<dyn VaultDirectory>,
    providers: UniverseModelProviders,
    cache: Arc<ModelDiscoveryCache>,
    catalog: Arc<ModelCatalog>,
}

/// How [`ModelDiscoveryService::model_facts`] may learn what a provider
/// reports about a model.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FactsLookup {
    /// Fetch the provider's list when no listing younger than
    /// [`MODEL_FACTS_MAX_AGE`] is cached. Run preparation.
    Fetch,
    /// Read only a listing already cached; never contact the provider.
    /// Gateway checks on write paths.
    CachedOnly,
}

/// One provider's model list as fetched, before the catalog applies. Views
/// are computed from it per call, so a listing stays valid whatever the
/// caller asks of it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ProviderListing {
    provider_id: String,
    /// The provider's API kinds: every model is listed under those of them
    /// the catalog allows it.
    api_kinds: Vec<String>,
    models: Vec<ListedModel>,
    status: ModelProviderDiscoveryView,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ListedModel {
    id: String,
    /// The provider's own name for the model, if it gives one.
    display_name: Option<String>,
    created_at_ms: Option<i64>,
    /// What the provider's list says about the model; empty for providers
    /// whose list reports nothing beyond identity.
    reported: ModelFacts,
}

impl ProviderListing {
    fn failed(provider_id: &str, api_kinds: &[&str], status: ModelProviderDiscoveryView) -> Self {
        Self {
            provider_id: provider_id.to_owned(),
            api_kinds: api_kinds.iter().map(|kind| (*kind).to_owned()).collect(),
            models: Vec::new(),
            status,
        }
    }

    fn is_failure(&self) -> bool {
        self.status.error.is_some()
    }
}

/// Provider listings keyed by the vault that serves the provider and the
/// provider id. One per process: a write through any address of a vault
/// invalidates the listing every universe sees.
pub(crate) struct ModelDiscoveryCache {
    slots: StdMutex<HashMap<(Uuid, String), Arc<ModelDiscoveryCacheSlot>>>,
    failure_ttl: Duration,
}

struct ModelDiscoveryCacheSlot {
    generation: AtomicU64,
    entry: tokio::sync::Mutex<Option<CachedProviderListing>>,
}

#[derive(Clone)]
struct CachedProviderListing {
    value: ProviderListing,
    inserted_at: Instant,
    generation: u64,
}

impl ModelDiscoveryCache {
    pub(crate) fn shared() -> Arc<Self> {
        Arc::new(Self::new(MODEL_DISCOVERY_FAILURE_CACHE_TTL))
    }

    fn new(failure_ttl: Duration) -> Self {
        Self {
            slots: StdMutex::new(HashMap::new()),
            failure_ttl,
        }
    }

    fn slot(&self, vault_id: Uuid, provider_id: &str) -> Arc<ModelDiscoveryCacheSlot> {
        self.slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry((vault_id, provider_id.to_owned()))
            .or_insert_with(|| {
                Arc::new(ModelDiscoveryCacheSlot {
                    generation: AtomicU64::new(0),
                    entry: tokio::sync::Mutex::new(None),
                })
            })
            .clone()
    }

    /// Forget every listing made through `vault_id`: the vault is gone, or
    /// it is a universe's own vault whose state this process let go.
    pub(crate) fn evict_vault(&self, vault_id: Uuid) {
        self.slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|(slot_vault, _), _| *slot_vault != vault_id);
    }

    fn invalidate(&self, vault_id: Uuid, provider_id: &str) {
        self.slot(vault_id, provider_id)
            .generation
            .fetch_add(1, Ordering::SeqCst);
    }

    /// The cached listing when a success is younger than `max_age` (a
    /// failure, younger than the failure TTL); otherwise a fresh one.
    async fn get_or_fetch<F, Fut>(
        &self,
        vault_id: Uuid,
        provider_id: &str,
        max_age: Duration,
        fetch: F,
    ) -> ProviderListing
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = ProviderListing>,
    {
        let slot = self.slot(vault_id, provider_id);
        // Holding this provider-local lock across the request is intentional:
        // callers for the same provider share one fetch, while other providers
        // retain independent locks and continue concurrently.
        let mut entry = slot.entry.lock().await;
        let generation = slot.generation.load(Ordering::SeqCst);
        if let Some(cached) = entry.as_ref()
            && cached.generation == generation
            && cached.inserted_at.elapsed() < self.ttl_for(&cached.value, max_age)
        {
            return cached.value.clone();
        }

        let value = fetch().await;
        if slot.generation.load(Ordering::SeqCst) == generation {
            *entry = Some(CachedProviderListing {
                value: value.clone(),
                inserted_at: Instant::now(),
                generation,
            });
        }
        value
    }

    /// A successful listing still valid for its vault, of any age, without
    /// fetching or waiting on a fetch in progress.
    fn peek(&self, vault_id: Uuid, provider_id: &str) -> Option<ProviderListing> {
        let slot = self.slot(vault_id, provider_id);
        let entry = slot.entry.try_lock().ok()?;
        let cached = entry.as_ref()?;
        (cached.generation == slot.generation.load(Ordering::SeqCst) && !cached.value.is_failure())
            .then(|| cached.value.clone())
    }

    fn ttl_for(&self, value: &ProviderListing, max_age: Duration) -> Duration {
        if value.is_failure() {
            self.failure_ttl
        } else {
            max_age
        }
    }
}

/// Where a universe's listing of one built-in provider comes from.
enum BuiltinSource {
    /// The provider is in no vault of the universe: listed without contacting
    /// it.
    NotConfigured,
    /// The vault lookup failed.
    Failed(ProviderKeyError),
    Vault(Uuid),
}

impl ModelDiscoveryService {
    pub(super) fn new(
        openai: Arc<openai::Client>,
        anthropic: Arc<anthropic::Client>,
        universe_id: Uuid,
        vaults: Arc<dyn VaultDirectory>,
        cache: Arc<ModelDiscoveryCache>,
        catalog: Arc<ModelCatalog>,
    ) -> Self {
        Self {
            openai,
            anthropic,
            universe_id,
            providers: UniverseModelProviders::new(universe_id, vaults.clone()),
            vaults,
            cache,
            catalog,
        }
    }

    /// Drop the cached listing of the provider row `auth_provider_id`
    /// (`model:<id>`) of `vault_id`.
    pub(super) fn invalidate_credential_provider(&self, vault_id: Uuid, auth_provider_id: &str) {
        if let Some(provider_id) = auth_provider_id.strip_prefix("model:")
            && !provider_id.is_empty()
        {
            self.cache.invalidate(vault_id, provider_id);
        }
    }

    /// The merged facts of `model`, or why the catalog refuses it under the
    /// model's API kind. The static layers (built-in data and deployment
    /// files) decide first, without any provider call; then, for providers
    /// whose list reports facts, what the provider reports joins them and
    /// the refusal is checked again. A discovery failure leaves only the
    /// static layers and never refuses on its own.
    pub(crate) async fn model_facts(
        &self,
        model: &ModelSelection,
        lookup: FactsLookup,
    ) -> Result<ResolvedModel, AgentApiError> {
        self.resolve_route(
            &model.provider_id,
            api_projection::api_kind_to_str(&model.api_kind),
            &model.model,
            lookup,
        )
        .await
    }

    /// [`Self::model_facts`] for a route named by its API kind string, which
    /// may be the transcription kind: refusal there is the provider's allow
    /// and deny lists and `denied`, never tool support.
    pub(crate) async fn resolve_route(
        &self,
        provider_id: &str,
        api_kind: &str,
        model: &str,
        lookup: FactsLookup,
    ) -> Result<ResolvedModel, AgentApiError> {
        let resolved = self.catalog.resolve(provider_id, model, None);
        refuse(&resolved, provider_id, api_kind, model)?;
        let Some(reported) = self.reported_facts(provider_id, model, lookup).await else {
            return Ok(resolved);
        };
        let resolved = self.catalog.resolve(provider_id, model, Some(&reported));
        refuse(&resolved, provider_id, api_kind, model)?;
        Ok(resolved)
    }

    /// Every layer's facts about a model, whether or not the catalog allows
    /// it.
    pub(crate) async fn known_facts(
        &self,
        provider_id: &str,
        model: &str,
        lookup: FactsLookup,
    ) -> ResolvedModel {
        let reported = self.reported_facts(provider_id, model, lookup).await;
        self.catalog.resolve(provider_id, model, reported.as_ref())
    }

    /// The input limit of `model`, from every layer; unknown when nothing
    /// describes it or the catalog refuses it (run preparation reports the
    /// refusal).
    pub(crate) async fn input_limit(&self, model: &ModelSelection) -> Option<u32> {
        self.model_facts(model, FactsLookup::Fetch)
            .await
            .ok()
            .and_then(|resolved| resolved.input_limit_tokens())
    }

    async fn reported_facts(
        &self,
        provider_id: &str,
        model: &str,
        lookup: FactsLookup,
    ) -> Option<ModelFacts> {
        if !reported::reports_facts(provider_id) {
            return None;
        }
        let listing = match lookup {
            FactsLookup::Fetch => {
                self.provider_listing(provider_id, MODEL_FACTS_MAX_AGE)
                    .await?
            }
            FactsLookup::CachedOnly => self.cached_listing(provider_id).await?,
        };
        reported_for(&listing, model)
    }

    /// The listing of one provider through the vault that serves it, fetched
    /// when none younger than `max_age` is cached. `None` when no vault of
    /// the universe serves it.
    async fn provider_listing(
        &self,
        provider_id: &str,
        max_age: Duration,
    ) -> Option<ProviderListing> {
        if provider_id == ANTHROPIC_PROVIDER_ID {
            let BuiltinSource::Vault(vault_id) = self.builtin_source(provider_id).await else {
                return None;
            };
            let source = self.source_for(vault_id);
            return Some(
                self.cache
                    .get_or_fetch(vault_id, provider_id, max_age, || {
                        self.list_anthropic_uncached(vault_id, source)
                    })
                    .await,
            );
        }
        if provider_id == OPENAI_PROVIDER_ID {
            return None;
        }
        let vault_id = self.providers.provider_vault(provider_id).await.ok()??;
        let (api_kinds, anonymous) = self.custom_endpoint(vault_id, provider_id).await?;
        Some(
            self.list_custom_provider(
                vault_id,
                provider_id.to_owned(),
                api_kinds,
                anonymous,
                max_age,
            )
            .await,
        )
    }

    /// A listing of the provider already cached for the vault that serves
    /// it. Looks the vault up, but never contacts the provider.
    async fn cached_listing(&self, provider_id: &str) -> Option<ProviderListing> {
        let vault_id = self.providers.provider_vault(provider_id).await.ok()??;
        self.cache.peek(vault_id, provider_id)
    }

    /// The API kinds a custom provider's endpoint declares, and whether it
    /// takes no credential.
    async fn custom_endpoint(
        &self,
        vault_id: Uuid,
        provider_id: &str,
    ) -> Option<(Vec<String>, bool)> {
        let row_id =
            credentials::CredentialProviderId::try_new(format!("model:{provider_id}")).ok()?;
        let record = self
            .vaults
            .vault(vault_id)
            .providers()
            .read_credential_provider(&row_id)
            .await
            .ok()?;
        let endpoint = model_endpoint(&record.config)?;
        Some((
            endpoint.api_kinds.clone(),
            matches!(
                record.config,
                credentials::CredentialProviderConfig::ModelEndpoint(_)
            ),
        ))
    }

    pub(super) async fn list(&self, selectable_only: bool) -> ModelListResponse {
        let (openai, anthropic, custom) = tokio::join!(
            self.list_openai(),
            self.list_anthropic(),
            self.list_custom_providers()
        );
        let mut listings = vec![openai, anthropic];
        listings.extend(custom);
        let mut models = Vec::new();
        let mut providers = Vec::with_capacity(listings.len());
        for listing in listings {
            models.extend(self.views(&listing, selectable_only));
            providers.push(listing.status);
        }
        models.sort_by(|left, right| {
            (
                &left.provider_id,
                &left.api_kind,
                &left.display_name,
                &left.model,
            )
                .cmp(&(
                    &right.provider_id,
                    &right.api_kind,
                    &right.display_name,
                    &right.model,
                ))
        });
        ModelListResponse {
            models,
            providers,
            api_kinds: views::api_kind_views(),
        }
    }

    /// The models of one listing as the catalog presents them: each under
    /// the provider's API kinds the catalog lists it for, without those it
    /// refuses there, and without hidden ones when `selectable_only`.
    fn views(&self, listing: &ProviderListing, selectable_only: bool) -> Vec<ModelView> {
        let fetched_at_ms = listing.status.fetched_at_ms.unwrap_or_default();
        let mut views = Vec::new();
        for listed in &listing.models {
            let resolved =
                self.catalog
                    .resolve(&listing.provider_id, &listed.id, Some(&listed.reported));
            if selectable_only && resolved.is_hidden() {
                continue;
            }
            for api_kind in resolved.listed_under(&listing.api_kinds) {
                if resolved.refusal(&api_kind).is_some() {
                    continue;
                }
                views.push(views::model_view(
                    &listing.provider_id,
                    &api_kind,
                    listed,
                    &resolved,
                    fetched_at_ms,
                ));
            }
        }
        views
    }

    /// How the universe reports a provider of `vault_id`: its own vault, or
    /// one attached to it.
    fn source_for(&self, vault_id: Uuid) -> ModelProviderCredentialSource {
        if vault_id == self.universe_id {
            ModelProviderCredentialSource::Universe
        } else {
            ModelProviderCredentialSource::Vault
        }
    }

    async fn builtin_source(&self, provider_id: &str) -> BuiltinSource {
        match self.providers.provider_vault(provider_id).await {
            Ok(Some(vault_id)) => BuiltinSource::Vault(vault_id),
            Ok(None) => BuiltinSource::NotConfigured,
            Err(error) => BuiltinSource::Failed(error),
        }
    }

    /// The listing of a built-in provider through the vault that serves it,
    /// or its absence without contacting the provider.
    async fn list_builtin<F, Fut>(
        &self,
        provider_id: &str,
        api_kinds: &[&str],
        fetch: F,
    ) -> ProviderListing
    where
        F: FnOnce(Uuid, ModelProviderCredentialSource) -> Fut,
        Fut: Future<Output = ProviderListing>,
    {
        match self.builtin_source(provider_id).await {
            BuiltinSource::Vault(vault_id) => {
                let source = self.source_for(vault_id);
                self.cache
                    .get_or_fetch(vault_id, provider_id, MODEL_DISCOVERY_CACHE_TTL, || {
                        fetch(vault_id, source)
                    })
                    .await
            }
            BuiltinSource::NotConfigured => ProviderListing::failed(
                provider_id,
                api_kinds,
                provider_failure(
                    provider_id,
                    api_kinds,
                    &DiscoveryError::ProviderKey(ProviderKeyError::not_configured(provider_id)),
                    ModelProviderCredentialSource::None,
                    None,
                ),
            ),
            BuiltinSource::Failed(error) => ProviderListing::failed(
                provider_id,
                api_kinds,
                provider_failure(
                    provider_id,
                    api_kinds,
                    &DiscoveryError::ProviderKey(error),
                    ModelProviderCredentialSource::None,
                    None,
                ),
            ),
        }
    }

    /// The provider as `vault_id` alone resolves it. A provider that left the
    /// vault since the lookup is reported unusable, never borrowed from
    /// another vault.
    async fn resolve_in_vault(
        &self,
        vault_id: Uuid,
        provider_id: &str,
    ) -> Result<ResolvedModelProvider, DiscoveryError> {
        use llm_runtime::ModelProviderResolver as _;
        self.vaults
            .vault(vault_id)
            .model_providers()
            .resolve_model_provider(provider_id)
            .await
            .map_err(DiscoveryError::ProviderKey)?
            .ok_or_else(|| {
                DiscoveryError::ProviderKey(ProviderKeyError::NotUsable {
                    provider_id: provider_id.to_owned(),
                    message: "provider row disappeared during discovery".to_owned(),
                })
            })
    }

    async fn list_openai(&self) -> ProviderListing {
        self.list_builtin(OPENAI_PROVIDER_ID, OPENAI_API_KINDS, |vault_id, source| {
            self.list_openai_uncached(vault_id, source)
        })
        .await
    }

    async fn list_openai_uncached(
        &self,
        vault_id: Uuid,
        source: ModelProviderCredentialSource,
    ) -> ProviderListing {
        let mut credential = ModelProviderCredentialStatus::Configured;
        let result = tokio::time::timeout(MODEL_DISCOVERY_TIMEOUT, async {
            let provider = self.resolve_in_vault(vault_id, OPENAI_PROVIDER_ID).await?;
            if provider.auth.is_none() {
                credential = ModelProviderCredentialStatus::NotRequired;
            }
            self.openai
                .list_models_with_transport(
                    Some(provider.as_request_auth()),
                    provider
                        .endpoint
                        .as_ref()
                        .map(|endpoint| &endpoint.transport),
                )
                .await
                .map_err(DiscoveryError::Provider)
        })
        .await
        .map_err(|_| DiscoveryError::Timeout)
        .and_then(|result| result);
        match result {
            Ok(response) => {
                let fetched_at_ms = discovery_now_ms();
                ProviderListing {
                    provider_id: OPENAI_PROVIDER_ID.to_owned(),
                    api_kinds: OPENAI_API_KINDS
                        .iter()
                        .map(|kind| (*kind).to_owned())
                        .collect(),
                    models: response
                        .parsed
                        .data
                        .iter()
                        .map(|model| reported::openai_listed_model(OPENAI_PROVIDER_ID, model))
                        .collect(),
                    status: provider_success(
                        OPENAI_PROVIDER_ID,
                        OPENAI_API_KINDS,
                        fetched_at_ms,
                        source,
                        credential,
                        vault_id,
                    ),
                }
            }
            Err(error) => ProviderListing::failed(
                OPENAI_PROVIDER_ID,
                OPENAI_API_KINDS,
                provider_failure(
                    OPENAI_PROVIDER_ID,
                    OPENAI_API_KINDS,
                    &error,
                    source,
                    Some(vault_id),
                ),
            ),
        }
    }

    async fn list_anthropic(&self) -> ProviderListing {
        self.list_builtin(
            ANTHROPIC_PROVIDER_ID,
            &[ANTHROPIC_MESSAGES_API_KIND],
            |vault_id, source| self.list_anthropic_uncached(vault_id, source),
        )
        .await
    }

    async fn list_anthropic_uncached(
        &self,
        vault_id: Uuid,
        source: ModelProviderCredentialSource,
    ) -> ProviderListing {
        let mut credential = ModelProviderCredentialStatus::Configured;
        let result = tokio::time::timeout(MODEL_DISCOVERY_TIMEOUT, async {
            let provider = self
                .resolve_in_vault(vault_id, ANTHROPIC_PROVIDER_ID)
                .await?;
            if provider.auth.is_none() {
                credential = ModelProviderCredentialStatus::NotRequired;
            }
            self.anthropic
                .list_models_with_auth(Some(provider.as_request_auth()))
                .await
                .map_err(DiscoveryError::Provider)
        })
        .await
        .map_err(|_| DiscoveryError::Timeout)
        .and_then(|result| result);
        match result {
            Ok(models) => ProviderListing {
                provider_id: ANTHROPIC_PROVIDER_ID.to_owned(),
                api_kinds: vec![ANTHROPIC_MESSAGES_API_KIND.to_owned()],
                models: models
                    .into_iter()
                    .map(reported::anthropic_listed_model)
                    .collect(),
                status: provider_success(
                    ANTHROPIC_PROVIDER_ID,
                    &[ANTHROPIC_MESSAGES_API_KIND],
                    discovery_now_ms(),
                    source,
                    credential,
                    vault_id,
                ),
            },
            Err(error) => ProviderListing::failed(
                ANTHROPIC_PROVIDER_ID,
                &[ANTHROPIC_MESSAGES_API_KIND],
                provider_failure(
                    ANTHROPIC_PROVIDER_ID,
                    &[ANTHROPIC_MESSAGES_API_KIND],
                    &error,
                    source,
                    Some(vault_id),
                ),
            ),
        }
    }

    /// The custom providers of every vault of the universe, in list order:
    /// an id the universe resolves from an earlier vault hides a later one,
    /// as it does for requests.
    async fn list_custom_providers(&self) -> Vec<ProviderListing> {
        let vault_ids = match self.vaults.universe_vaults(self.universe_id).await {
            Ok(vault_ids) => vault_ids,
            Err(error) => {
                tracing::warn!(error = %error, "list universe vaults for model discovery");
                return Vec::new();
            }
        };
        let mut seen: BTreeSet<String> = [OPENAI_PROVIDER_ID, ANTHROPIC_PROVIDER_ID]
            .into_iter()
            .map(str::to_owned)
            .collect();
        let mut providers = Vec::new();
        for vault_id in vault_ids {
            let records = match self
                .vaults
                .vault(vault_id)
                .providers()
                .list_credential_providers()
                .await
            {
                Ok(records) => records,
                Err(error) => {
                    tracing::warn!(error = %error, %vault_id, "list vault model providers for discovery");
                    continue;
                }
            };
            for record in records {
                let Some(provider_id) = record.provider_id.as_str().strip_prefix("model:") else {
                    continue;
                };
                if !seen.insert(provider_id.to_owned()) {
                    continue;
                }
                let Some(endpoint) = model_endpoint(&record.config) else {
                    continue;
                };
                providers.push((
                    vault_id,
                    provider_id.to_owned(),
                    endpoint.api_kinds.clone(),
                    matches!(
                        record.config,
                        credentials::CredentialProviderConfig::ModelEndpoint(_)
                    ),
                ));
            }
        }
        join_all(providers.into_iter().map(
            |(vault_id, provider_id, api_kinds, anonymous)| async move {
                self.list_custom_provider(
                    vault_id,
                    provider_id,
                    api_kinds,
                    anonymous,
                    MODEL_DISCOVERY_CACHE_TTL,
                )
                .await
            },
        ))
        .await
    }

    async fn list_custom_provider(
        &self,
        vault_id: Uuid,
        provider_id: String,
        api_kinds: Vec<String>,
        anonymous: bool,
        max_age: Duration,
    ) -> ProviderListing {
        let cache_key = provider_id.clone();
        let source = self.source_for(vault_id);
        self.cache
            .get_or_fetch(vault_id, &cache_key, max_age, || {
                self.list_custom_provider_uncached(
                    vault_id,
                    source,
                    provider_id,
                    api_kinds,
                    anonymous,
                )
            })
            .await
    }

    async fn list_custom_provider_uncached(
        &self,
        vault_id: Uuid,
        source: ModelProviderCredentialSource,
        provider_id: String,
        api_kinds: Vec<String>,
        anonymous: bool,
    ) -> ProviderListing {
        let result = tokio::time::timeout(MODEL_DISCOVERY_TIMEOUT, async {
            let provider = self.resolve_in_vault(vault_id, &provider_id).await?;
            let endpoint = provider.endpoint.as_ref().ok_or_else(|| {
                DiscoveryError::ProviderKey(ProviderKeyError::NotUsable {
                    provider_id: provider_id.clone(),
                    message: "custom provider has no endpoint".to_owned(),
                })
            })?;
            self.openai
                .list_models_with_transport(
                    Some(provider.as_request_auth()),
                    Some(&endpoint.transport),
                )
                .await
                .map_err(DiscoveryError::Provider)
        })
        .await
        .map_err(|_| DiscoveryError::Timeout)
        .and_then(|result| result);
        let kinds = api_kinds.iter().map(String::as_str).collect::<Vec<_>>();
        match result {
            Ok(response) => ProviderListing {
                models: response
                    .parsed
                    .data
                    .iter()
                    .map(|model| reported::openai_listed_model(&provider_id, model))
                    .collect(),
                status: provider_success(
                    &provider_id,
                    &kinds,
                    discovery_now_ms(),
                    source,
                    if anonymous {
                        ModelProviderCredentialStatus::NotRequired
                    } else {
                        ModelProviderCredentialStatus::Configured
                    },
                    vault_id,
                ),
                provider_id,
                api_kinds,
            },
            Err(error) => ProviderListing::failed(
                &provider_id,
                &kinds,
                provider_failure(&provider_id, &kinds, &error, source, Some(vault_id)),
            ),
        }
    }
}

/// What a listing reports about one model, by exact id.
fn reported_for(listing: &ProviderListing, model: &str) -> Option<ModelFacts> {
    listing
        .models
        .iter()
        .find(|listed| listed.id == model)
        .map(|listed| listed.reported.clone())
}

/// The catalog's refusal of a resolved model as a typed error.
fn refuse(
    resolved: &ResolvedModel,
    provider_id: &str,
    api_kind: &str,
    model: &str,
) -> Result<(), AgentApiError> {
    match resolved.refusal(api_kind) {
        Some(refusal) => Err(AgentApiError::model_not_allowed(views::refusal_view(
            provider_id,
            api_kind,
            model,
            refusal,
        ))),
        None => Ok(()),
    }
}

fn model_endpoint(
    config: &credentials::CredentialProviderConfig,
) -> Option<&credentials::ModelEndpointConfig> {
    match config {
        credentials::CredentialProviderConfig::ModelApiKey(config) => config.endpoint.as_ref(),
        credentials::CredentialProviderConfig::ModelOAuth(config) => config.endpoint.as_ref(),
        credentials::CredentialProviderConfig::ModelEndpoint(config) => Some(&config.endpoint),
        credentials::CredentialProviderConfig::GitHubApp(_) => None,
    }
}

fn provider_success(
    provider_id: &str,
    api_kinds: &[&str],
    fetched_at_ms: i64,
    source: ModelProviderCredentialSource,
    credential: ModelProviderCredentialStatus,
    vault_id: Uuid,
) -> ModelProviderDiscoveryView {
    ModelProviderDiscoveryView {
        provider_id: provider_id.to_owned(),
        api_kinds: api_kinds.iter().map(|kind| (*kind).to_owned()).collect(),
        fetched_at_ms: Some(fetched_at_ms),
        error: None,
        credential,
        credential_source: source,
        vault: Some(vault_id.to_string()),
    }
}

fn discovery_now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or(0)
}

/// A failed listing. `source` is where the provider was found, and `vault`
/// the vault it was found in; both are absent for a provider in no vault.
fn provider_failure(
    provider_id: &str,
    api_kinds: &[&str],
    error: &DiscoveryError,
    source: ModelProviderCredentialSource,
    vault_id: Option<Uuid>,
) -> ModelProviderDiscoveryView {
    let (credential, credential_source) = error.credential_status(source);
    ModelProviderDiscoveryView {
        provider_id: provider_id.to_owned(),
        api_kinds: api_kinds.iter().map(|kind| (*kind).to_owned()).collect(),
        fetched_at_ms: None,
        error: Some(error.sanitized_message()),
        credential,
        credential_source,
        vault: vault_id
            .filter(|_| credential_source != ModelProviderCredentialSource::None)
            .map(|vault_id| vault_id.to_string()),
    }
}

enum DiscoveryError {
    ProviderKey(ProviderKeyError),
    Provider(LlmApiError),
    Timeout,
}

impl DiscoveryError {
    /// Typed credential status for the client, derived from the failure and
    /// the source of the provider record that was attempted.
    fn credential_status(
        &self,
        attempted: ModelProviderCredentialSource,
    ) -> (ModelProviderCredentialStatus, ModelProviderCredentialSource) {
        match self {
            // In no vault of the universe: nothing to send.
            Self::ProviderKey(ProviderKeyError::NotConfigured { .. }) => (
                ModelProviderCredentialStatus::Missing,
                ModelProviderCredentialSource::None,
            ),
            // A record is declared without its API key yet.
            Self::ProviderKey(ProviderKeyError::KeyNotSet { .. }) => {
                (ModelProviderCredentialStatus::Missing, attempted)
            }
            // A record exists but is disabled/legacy/unusable.
            Self::ProviderKey(ProviderKeyError::NotUsable { .. }) => {
                (ModelProviderCredentialStatus::Invalid, attempted)
            }
            // The client had nothing to send.
            Self::Provider(LlmApiError::Configuration(_)) => (
                ModelProviderCredentialStatus::Missing,
                ModelProviderCredentialSource::None,
            ),
            Self::Provider(LlmApiError::HttpStatus(error))
                if error.status == 401 || error.status == 403 =>
            {
                (ModelProviderCredentialStatus::Invalid, attempted)
            }
            _ => (ModelProviderCredentialStatus::Configured, attempted),
        }
    }

    fn sanitized_message(&self) -> String {
        match self {
            // Names the provider and where to set its key; holds no secret.
            Self::ProviderKey(
                ProviderKeyError::KeyNotSet { message, .. }
                | ProviderKeyError::NotConfigured { message, .. },
            ) => message.clone(),
            Self::ProviderKey(ProviderKeyError::NotUsable { .. }) => {
                "provider credential is not usable".to_owned()
            }
            Self::ProviderKey(ProviderKeyError::Backend { .. }) => {
                "provider credential lookup failed".to_owned()
            }
            Self::Provider(LlmApiError::Configuration(_)) => {
                "provider credential is not configured".to_owned()
            }
            Self::Provider(LlmApiError::Transport(_)) => "provider request failed".to_owned(),
            Self::Provider(LlmApiError::HttpStatus(error)) => {
                format!("provider returned HTTP {}", error.status)
            }
            Self::Provider(LlmApiError::Decode(_)) => {
                "provider returned an invalid model list".to_owned()
            }
            Self::Provider(LlmApiError::Stream(_))
            | Self::Provider(LlmApiError::Unsupported(_)) => {
                "provider model discovery is unavailable".to_owned()
            }
            Self::Timeout => "provider model discovery timed out".to_owned(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::BTreeMap,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
    };

    use credentials::{
        CreateCredentialProviderRecord, CredentialProviderConfig, CredentialProviderId,
        CredentialProviderKind, CredentialProviderStatus, CredentialProviderStore, CredentialStore,
        ModelEndpointConfig, ModelEndpointOnlyConfig,
    };
    use tokio::{
        io::{AsyncReadExt as _, AsyncWriteExt as _},
        net::TcpListener,
        sync::Notify,
    };

    use super::*;
    use crate::credential_vaults::testing::{MemoryVault, MemoryVaults};

    const UNIVERSE: Uuid = Uuid::from_u128(1);
    const SHARED: Uuid = Uuid::from_u128(10);

    /// Discovery for `UNIVERSE` over `vaults`, with clients that send no key
    /// of their own and reach nothing unless an endpoint says where.
    fn discovery_service(vaults: Arc<MemoryVaults>) -> ModelDiscoveryService {
        discovery_service_with(vaults, ModelCatalog::builtin())
    }

    fn discovery_service_with(
        vaults: Arc<MemoryVaults>,
        catalog: Arc<ModelCatalog>,
    ) -> ModelDiscoveryService {
        let mut openai_config = openai::Config::without_api_key();
        openai_config.base_url = "http://127.0.0.1:9/v1".to_owned();
        let mut anthropic_config = anthropic::Config::without_api_key();
        anthropic_config.base_url = "http://127.0.0.1:9/v1".to_owned();
        ModelDiscoveryService::new(
            Arc::new(openai::Client::new(openai_config).expect("OpenAI client")),
            Arc::new(anthropic::Client::new(anthropic_config).expect("Anthropic client")),
            UNIVERSE,
            vaults,
            ModelDiscoveryCache::shared(),
            catalog,
        )
    }

    /// The built-in data plus one deployment file.
    fn catalog_with(file: &str) -> Arc<ModelCatalog> {
        Arc::new(
            ModelCatalog::with_deployment_files(&[llm_catalog::CatalogSource {
                name: "site.yaml",
                text: file,
            }])
            .expect("catalog file"),
        )
    }

    async fn declare_endpoint(
        vault: &MemoryVault,
        provider_id: &str,
        endpoint: ModelEndpointConfig,
    ) {
        vault
            .providers
            .create_credential_provider(CreateCredentialProviderRecord {
                provider_id: CredentialProviderId::new(provider_id),
                display_name: None,
                config: CredentialProviderConfig::ModelEndpoint(ModelEndpointOnlyConfig {
                    endpoint,
                }),
                credential_secret: None,
                status: CredentialProviderStatus::Active,
                bindable: None,
                created_at_ms: 1,
            })
            .await
            .expect("provider row");
    }

    fn cached_discovery(provider_id: &str, error: Option<&str>) -> ProviderListing {
        ProviderListing {
            provider_id: provider_id.to_owned(),
            api_kinds: vec![OPENAI_RESPONSES_API_KIND.to_owned()],
            models: Vec::new(),
            status: ModelProviderDiscoveryView {
                provider_id: provider_id.to_owned(),
                api_kinds: vec![OPENAI_RESPONSES_API_KIND.to_owned()],
                fetched_at_ms: error.is_none().then_some(1),
                error: error.map(str::to_owned),
                credential: ModelProviderCredentialStatus::Configured,
                credential_source: ModelProviderCredentialSource::Universe,
                vault: None,
            },
        }
    }

    /// A successful listing of `models` (id, reported facts) under `api_kinds`.
    fn listing(
        provider_id: &str,
        api_kinds: &[&str],
        models: &[(&str, ModelFacts)],
    ) -> ProviderListing {
        ProviderListing {
            provider_id: provider_id.to_owned(),
            api_kinds: api_kinds.iter().map(|kind| (*kind).to_owned()).collect(),
            models: models
                .iter()
                .map(|(id, reported)| ListedModel {
                    id: (*id).to_owned(),
                    display_name: None,
                    created_at_ms: Some(1_000),
                    reported: reported.clone(),
                })
                .collect(),
            status: provider_success(
                provider_id,
                api_kinds,
                42,
                ModelProviderCredentialSource::Universe,
                ModelProviderCredentialStatus::Configured,
                UNIVERSE,
            ),
        }
    }

    /// Every listing's models, unfiltered, and the provider statuses.
    fn split(
        service: &ModelDiscoveryService,
        listings: Vec<ProviderListing>,
    ) -> (Vec<ModelView>, Vec<ModelProviderDiscoveryView>) {
        let models = listings
            .iter()
            .flat_map(|listing| service.views(listing, false))
            .collect();
        (
            models,
            listings.into_iter().map(|listing| listing.status).collect(),
        )
    }

    fn routes(views: &[ModelView]) -> Vec<(String, String)> {
        views
            .iter()
            .map(|view| (view.model.clone(), view.api_kind.clone()))
            .collect()
    }

    async fn model_list_server() -> (String, tokio::task::JoinHandle<String>) {
        model_list_server_with(
            r#"{"object":"list","data":[{"id":"local-model","object":"model","created":1,"owned_by":"local"}]}"#,
        )
        .await
    }

    /// A model list endpoint that answers one request with `body`.
    async fn model_list_server_with(
        body: &'static str,
    ) -> (String, tokio::task::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let address = listener.local_addr().expect("address");
        let task = tokio::spawn(async move { answer_model_list(&listener, body).await });
        (format!("http://{address}/v1"), task)
    }

    /// A model list endpoint that answers every request with `body` and
    /// counts them.
    async fn counting_model_list_server(body: &'static str) -> (String, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let address = listener.local_addr().expect("address");
        let requests = Arc::new(AtomicUsize::new(0));
        let counted = requests.clone();
        tokio::spawn(async move {
            loop {
                answer_model_list(&listener, body).await;
                counted.fetch_add(1, Ordering::SeqCst);
            }
        });
        (format!("http://{address}/v1"), requests)
    }

    async fn answer_model_list(listener: &TcpListener, body: &str) -> String {
        let (mut stream, _) = listener.accept().await.expect("accept");
        let mut bytes = Vec::new();
        let mut buffer = [0_u8; 2048];
        loop {
            let read = stream.read(&mut buffer).await.expect("read");
            if read == 0 {
                break;
            }
            bytes.extend_from_slice(&buffer[..read]);
            if bytes.windows(4).any(|window| window == b"\r\n\r\n") {
                break;
            }
        }
        let response = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        stream.write_all(response.as_bytes()).await.expect("write");
        String::from_utf8(bytes).expect("request")
    }

    #[tokio::test(flavor = "current_thread")]
    async fn discovery_cache_singleflights_concurrent_provider_requests() {
        let cache = Arc::new(ModelDiscoveryCache::new(Duration::from_secs(60)));
        let calls = Arc::new(AtomicUsize::new(0));
        let mut tasks = Vec::new();
        for _ in 0..12 {
            let cache = cache.clone();
            let calls = calls.clone();
            tasks.push(tokio::spawn(async move {
                cache
                    .get_or_fetch(UNIVERSE, "openai", Duration::from_secs(60), || async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        tokio::time::sleep(Duration::from_millis(10)).await;
                        cached_discovery("openai", None)
                    })
                    .await
            }));
        }

        for task in tasks {
            assert!(task.await.expect("join").status.error.is_none());
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn evicting_a_vault_drops_only_its_listings() {
        let cache = ModelDiscoveryCache::new(Duration::from_secs(60));
        let calls = AtomicUsize::new(0);
        let list = |vault_id| {
            let calls = &calls;
            let cache = &cache;
            async move {
                cache
                    .get_or_fetch(vault_id, "openai", Duration::from_secs(60), || async {
                        calls.fetch_add(1, Ordering::SeqCst);
                        cached_discovery("openai", None)
                    })
                    .await
            }
        };
        list(UNIVERSE).await;
        list(SHARED).await;
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        cache.evict_vault(UNIVERSE);
        assert!(
            cache
                .slots
                .lock()
                .unwrap()
                .keys()
                .all(|(vault_id, _)| *vault_id == SHARED)
        );
        // The shared vault's listing is still cached; the evicted one is
        // fetched again.
        list(SHARED).await;
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        list(UNIVERSE).await;
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn discovery_cache_retries_failures_after_the_negative_ttl() {
        let cache = ModelDiscoveryCache::new(Duration::from_millis(20));
        let calls = AtomicUsize::new(0);

        for _ in 0..2 {
            cache
                .get_or_fetch(UNIVERSE, "openai", Duration::from_secs(60), || async {
                    calls.fetch_add(1, Ordering::SeqCst);
                    cached_discovery("openai", Some("failed"))
                })
                .await;
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        tokio::time::sleep(Duration::from_millis(50)).await;
        cache
            .get_or_fetch(UNIVERSE, "openai", Duration::from_secs(60), || async {
                calls.fetch_add(1, Ordering::SeqCst);
                cached_discovery("openai", Some("failed again"))
            })
            .await;
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn discovery_cache_refreshes_successes_after_the_positive_ttl() {
        let cache = ModelDiscoveryCache::new(Duration::from_secs(60));
        let calls = AtomicUsize::new(0);

        for _ in 0..2 {
            cache
                .get_or_fetch(UNIVERSE, "openai", Duration::from_millis(20), || async {
                    calls.fetch_add(1, Ordering::SeqCst);
                    cached_discovery("openai", None)
                })
                .await;
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        tokio::time::sleep(Duration::from_millis(50)).await;
        cache
            .get_or_fetch(UNIVERSE, "openai", Duration::from_millis(20), || async {
                calls.fetch_add(1, Ordering::SeqCst);
                cached_discovery("openai", None)
            })
            .await;
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn invalidation_prevents_an_old_inflight_result_from_being_cached() {
        let cache = Arc::new(ModelDiscoveryCache::new(Duration::from_secs(60)));
        let calls = Arc::new(AtomicUsize::new(0));
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let task = {
            let cache = cache.clone();
            let calls = calls.clone();
            let started = started.clone();
            let release = release.clone();
            tokio::spawn(async move {
                cache
                    .get_or_fetch(UNIVERSE, "openai", Duration::from_secs(60), || async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        started.notify_one();
                        release.notified().await;
                        cached_discovery("openai", None)
                    })
                    .await
            })
        };

        started.notified().await;
        cache.invalidate(UNIVERSE, "openai");
        release.notify_one();
        task.await.expect("join");

        cache
            .get_or_fetch(UNIVERSE, "openai", Duration::from_secs(60), || async {
                calls.fetch_add(1, Ordering::SeqCst);
                cached_discovery("openai", None)
            })
            .await;
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn provider_errors_do_not_expose_raw_upstream_messages() {
        let error = DiscoveryError::Provider(LlmApiError::Decode(
            llm_clients::DecodeError::with_raw("invalid", "secret upstream body"),
        ));
        assert_eq!(
            error.sanitized_message(),
            "provider returned an invalid model list"
        );
    }

    #[test]
    fn credential_status_distinguishes_missing_invalid_and_configured() {
        use ModelProviderCredentialSource as Source;
        use ModelProviderCredentialStatus as Status;

        let not_configured =
            DiscoveryError::ProviderKey(ProviderKeyError::not_configured("openai"));
        assert_eq!(
            not_configured.credential_status(Source::None),
            (Status::Missing, Source::None)
        );
        assert_eq!(
            not_configured.sanitized_message(),
            "model provider openai is not configured for this universe; add it under Models"
        );

        let unusable = DiscoveryError::ProviderKey(ProviderKeyError::NotUsable {
            provider_id: "openai".to_owned(),
            message: "disabled".to_owned(),
        });
        assert_eq!(
            unusable.credential_status(Source::Vault),
            (Status::Invalid, Source::Vault)
        );

        let key_not_set = DiscoveryError::ProviderKey(ProviderKeyError::KeyNotSet {
            provider_id: "openai".to_owned(),
            message: "no key".to_owned(),
        });
        assert_eq!(
            key_not_set.credential_status(Source::Universe),
            (Status::Missing, Source::Universe)
        );

        let rejected = DiscoveryError::Provider(LlmApiError::HttpStatus(Box::new(
            llm_clients::ProviderHttpError::new(
                "openai:responses",
                reqwest::StatusCode::UNAUTHORIZED,
                "unauthorized",
                Default::default(),
            ),
        )));
        assert_eq!(
            rejected.credential_status(Source::Universe),
            (Status::Invalid, Source::Universe)
        );

        let transport = DiscoveryError::Provider(LlmApiError::Decode(
            llm_clients::DecodeError::with_raw("invalid", "body"),
        ));
        assert_eq!(
            transport.credential_status(Source::Vault),
            (Status::Configured, Source::Vault)
        );
    }

    #[test]
    fn openai_models_are_exposed_through_their_api_kinds() {
        let service = discovery_service(Arc::new(MemoryVaults::new()));
        let listing = listing(
            OPENAI_PROVIDER_ID,
            OPENAI_API_KINDS,
            &[
                ("gpt-6.1-terra", ModelFacts::default()),
                ("gpt-7-preview", ModelFacts::default()),
            ],
        );

        let views = service.views(&listing, true);

        // GPT-6 runs agents through Responses only; a model the catalog does
        // not describe is offered through both agent API kinds.
        let mut routes = routes(&views);
        routes.sort();
        assert_eq!(
            routes,
            [
                (
                    "gpt-6.1-terra".to_owned(),
                    OPENAI_RESPONSES_API_KIND.to_owned()
                ),
                (
                    "gpt-7-preview".to_owned(),
                    OPENAI_COMPLETIONS_API_KIND.to_owned()
                ),
                (
                    "gpt-7-preview".to_owned(),
                    OPENAI_RESPONSES_API_KIND.to_owned()
                ),
            ]
        );
        for view in &views {
            assert_eq!(view.created_at_ms, Some(1_000));
            assert_eq!(view.fetched_at_ms, 42);
        }
        let terra = views
            .iter()
            .find(|view| view.model == "gpt-6.1-terra")
            .unwrap();
        assert_eq!(
            terra.capabilities.reasoning_efforts,
            Some(
                ["none", "low", "medium", "high", "xhigh", "max"]
                    .map(str::to_owned)
                    .to_vec()
            )
        );
    }

    #[test]
    fn speech_discovery_uses_the_audio_route_and_offers_gpt_transcribe() {
        let service = discovery_service(Arc::new(MemoryVaults::new()));
        let ids = [
            "gpt-transcribe",
            "whisper-1",
            "gpt-4o-transcribe",
            "gpt-4o-mini-transcribe",
            "gpt-4o-mini-transcribe-2025-12-15",
        ];
        let models = ids.map(|id| (id, ModelFacts::default()));
        let speech = listing(OPENAI_PROVIDER_ID, OPENAI_API_KINDS, &models);

        // Pickers offer gpt-transcribe; the superseded models are listed,
        // hidden, on the audio route only.
        let offered = service.views(&speech, true);
        assert_eq!(
            routes(&offered),
            [(
                "gpt-transcribe".to_owned(),
                OPENAI_AUDIO_API_KIND.to_owned()
            )]
        );
        let views = service.views(&speech, false);
        assert_eq!(
            routes(&views),
            ids.map(|id| (id.to_owned(), OPENAI_AUDIO_API_KIND.to_owned()))
        );
        for view in &views {
            assert_eq!(view.capabilities.reasoning_efforts, None, "{}", view.model);
        }
        // Diarization and realtime models are not file-transcription routes,
        // and agent models are not transcription routes.
        let others = [
            "gpt-4o-transcribe-diarize",
            "gpt-live-transcribe",
            "gpt-realtime-whisper",
            "gpt-6-sol",
            "gpt-4o-mini-tts",
        ]
        .map(|id| (id, ModelFacts::default()));
        let views = service.views(
            &listing(OPENAI_PROVIDER_ID, OPENAI_API_KINDS, &others),
            false,
        );
        assert!(
            views
                .iter()
                .all(|view| view.api_kind != OPENAI_AUDIO_API_KIND)
        );
    }

    #[test]
    fn listing_merges_catalog_facts_onto_provider_models() {
        let service = discovery_service(Arc::new(MemoryVaults::new()));

        let views = service.views(
            &listing(
                OPENAI_PROVIDER_ID,
                OPENAI_API_KINDS,
                &[("gpt-6.2-sol", ModelFacts::default())],
            ),
            true,
        );

        let view = &views[0];
        assert_eq!(view.display_name, "GPT-6.2 Sol");
        assert_eq!(view.released_at.as_deref(), Some("2026-11-17"));
        assert_eq!(view.capabilities.max_input_tokens, Some(922_000));
        assert_eq!(view.capabilities.max_output_tokens, Some(128_000));
        assert_eq!(view.tools, Some(true));
        assert!(
            view.pricing
                .as_ref()
                .is_some_and(|pricing| pricing.input.is_some())
        );
        assert_eq!(view.defaults.reasoning_effort.as_deref(), Some("medium"));
        assert_eq!(view.fact_sources, [api::ModelFactSource::BuiltIn]);
        assert_eq!(view.visibility, api::ModelVisibility::Shown);
    }

    #[test]
    fn selectable_only_omits_hidden_models() {
        let service = discovery_service(Arc::new(MemoryVaults::new()));
        let listing = listing(
            OPENAI_PROVIDER_ID,
            OPENAI_API_KINDS,
            &[
                ("gpt-6.2-sol", ModelFacts::default()),
                ("computer-use-preview", ModelFacts::default()),
                ("gpt-4o", ModelFacts::default()),
                // Hidden, and without tool calling: never an agent route.
                ("text-embedding-3-large", ModelFacts::default()),
            ],
        );

        let selectable = service.views(&listing, true);
        let all = service.views(&listing, false);

        assert!(!selectable.is_empty());
        assert!(selectable.iter().all(|view| view.model == "gpt-6.2-sol"));
        let preview = all
            .iter()
            .find(|view| view.model == "computer-use-preview")
            .expect("hidden models are listed without selectableOnly");
        assert_eq!(preview.visibility, api::ModelVisibility::Hidden);
        assert_eq!(
            preview.visibility_reason.as_deref(),
            Some("Not a text-generation model.")
        );
        assert!(all.iter().any(|view| view.model == "gpt-4o"));
        assert!(
            all.iter()
                .all(|view| view.model != "text-embedding-3-large")
        );
    }

    #[test]
    fn denied_and_disallowed_models_are_never_listed() {
        let service = discovery_service_with(
            Arc::new(MemoryVaults::new()),
            catalog_with(
                r#"
version: 1
providers:
  openai:
    deny: ["gpt-6.1*"]
    models:
      gpt-6.2-sol: { visibility: denied, reason: "Too expensive." }
  litellm:
    allow: [acme-*]
"#,
            ),
        );

        for selectable_only in [true, false] {
            let openai = service.views(
                &listing(
                    OPENAI_PROVIDER_ID,
                    OPENAI_API_KINDS,
                    &[
                        ("gpt-6.2-sol", ModelFacts::default()),
                        ("gpt-6.1-terra", ModelFacts::default()),
                        ("gpt-6-luna", ModelFacts::default()),
                    ],
                ),
                selectable_only,
            );
            assert!(openai.iter().all(|view| view.model == "gpt-6-luna"));
            assert!(!openai.is_empty());
            let custom = service.views(
                &listing(
                    "litellm",
                    &[OPENAI_COMPLETIONS_API_KIND],
                    &[
                        ("acme-large", ModelFacts::default()),
                        ("other", ModelFacts::default()),
                    ],
                ),
                selectable_only,
            );
            assert_eq!(
                routes(&custom),
                [(
                    "acme-large".to_owned(),
                    OPENAI_COMPLETIONS_API_KIND.to_owned()
                )]
            );
        }
    }

    #[test]
    fn models_without_tools_are_omitted_on_agent_kinds_only() {
        let service = discovery_service_with(
            Arc::new(MemoryVaults::new()),
            catalog_with(
                r#"
version: 1
providers:
  gateway:
    models:
      "*-embed": { tools: false }
"#,
            ),
        );

        let views = service.views(
            &listing(
                "gateway",
                &[OPENAI_COMPLETIONS_API_KIND, OPENAI_AUDIO_API_KIND],
                &[
                    ("text-embed", ModelFacts::default()),
                    ("chat", ModelFacts::default()),
                ],
            ),
            false,
        );

        assert_eq!(
            routes(&views),
            [
                ("text-embed".to_owned(), OPENAI_AUDIO_API_KIND.to_owned()),
                ("chat".to_owned(), OPENAI_COMPLETIONS_API_KIND.to_owned()),
                ("chat".to_owned(), OPENAI_AUDIO_API_KIND.to_owned()),
            ]
        );
    }

    #[test]
    fn provider_reported_facts_override_builtin_and_files_override_both() {
        let reported = ModelFacts {
            name: Some("Router: GPT-6.2 Sol".to_owned()),
            limits: llm_catalog::LimitFacts {
                input: None,
                output: Some(100_000),
                context: Some(400_000),
            },
            ..ModelFacts::default()
        };
        let builtin_only = discovery_service(Arc::new(MemoryVaults::new()));
        let with_file = discovery_service_with(
            Arc::new(MemoryVaults::new()),
            catalog_with(
                r#"
version: 1
providers:
  openrouter:
    models:
      gpt-6.2-sol: { name: "Site name" }
"#,
            ),
        );
        let listing = listing(
            "openrouter",
            &[OPENAI_COMPLETIONS_API_KIND],
            &[("openai/gpt-6.2-sol", reported)],
        );

        let view = &builtin_only.views(&listing, true)[0];
        assert_eq!(view.display_name, "Router: GPT-6.2 Sol");
        // The provider's window less its output, capped at a quarter.
        assert_eq!(view.capabilities.max_input_tokens, Some(300_000));
        assert_eq!(view.capabilities.max_output_tokens, Some(100_000));
        // The built-in efforts still apply under the vendor prefix.
        assert!(view.capabilities.reasoning_efforts.is_some());
        assert_eq!(
            view.fact_sources,
            [
                api::ModelFactSource::BuiltIn,
                api::ModelFactSource::Provider
            ]
        );

        let view = &with_file.views(&listing, true)[0];
        assert_eq!(view.display_name, "Site name");
        assert_eq!(
            view.fact_sources,
            [
                api::ModelFactSource::BuiltIn,
                api::ModelFactSource::Provider,
                api::ModelFactSource::Deployment
            ]
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn site_file_limits_apply_to_a_custom_provider() {
        let (base_url, server) = model_list_server_with(
            r#"{"object":"list","data":[{"id":"acme-finetune","object":"model"}]}"#,
        )
        .await;
        let vaults = Arc::new(MemoryVaults::new());
        vaults.attach(UNIVERSE, &[]);
        declare_endpoint(
            &vaults.memory(UNIVERSE),
            "model:litellm",
            ModelEndpointConfig {
                base_url,
                headers: BTreeMap::new(),
                api_kinds: vec![OPENAI_COMPLETIONS_API_KIND.to_owned()],
            },
        )
        .await;
        let service = discovery_service_with(
            vaults,
            catalog_with(
                r#"
version: 1
providers:
  litellm:
    models:
      acme-finetune:
        limits: { context: 128000 }
        input: [text]
"#,
            ),
        );

        let listed = service.list(true).await;

        let view = listed
            .models
            .iter()
            .find(|view| view.provider_id == "litellm")
            .expect("custom provider model");
        assert_eq!(view.capabilities.max_input_tokens, Some(128_000));
        assert_eq!(view.input_types, Some(vec![api::ModelInputType::Text]));
        assert_eq!(view.fact_sources, [api::ModelFactSource::Deployment]);
        assert_eq!(
            listed
                .api_kinds
                .iter()
                .map(|kind| kind.api_kind.as_str())
                .collect::<Vec<_>>(),
            [
                OPENAI_RESPONSES_API_KIND,
                OPENAI_COMPLETIONS_API_KIND,
                ANTHROPIC_MESSAGES_API_KIND
            ]
        );
        assert!(
            listed.api_kinds[0]
                .reasoning_efforts
                .contains(&"max".to_owned())
        );
        server.await.expect("endpoint contacted");
    }

    const OPENROUTER_LIST: &str = r#"{"data":[{"id":"vendor/acme-chat","name":"Vendor: Acme Chat","created":1780000000,"context_length":200000,"architecture":{"input_modalities":["text","image"]},"top_provider":{"max_completion_tokens":20000},"supported_parameters":["tools"],"pricing":{"prompt":"0.000001","completion":"0.000004"}},{"id":"vendor/no-tools","supported_parameters":["max_tokens"]}]}"#;

    async fn openrouter_service(
        base_url: String,
        catalog: Arc<ModelCatalog>,
    ) -> ModelDiscoveryService {
        let vaults = Arc::new(MemoryVaults::new());
        vaults.attach(UNIVERSE, &[]);
        declare_endpoint(
            &vaults.memory(UNIVERSE),
            "model:openrouter",
            ModelEndpointConfig {
                base_url,
                headers: BTreeMap::new(),
                api_kinds: vec![OPENAI_COMPLETIONS_API_KIND.to_owned()],
            },
        )
        .await;
        discovery_service_with(vaults, catalog)
    }

    fn openrouter_model(model: &str) -> ModelSelection {
        ModelSelection {
            api_kind: ProviderApiKind::OpenAiCompletions,
            provider_id: "openrouter".to_owned(),
            model: model.to_owned(),
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn openrouter_listing_reports_its_own_facts() {
        let (base_url, _requests) = counting_model_list_server(OPENROUTER_LIST).await;
        let service = openrouter_service(base_url, ModelCatalog::builtin()).await;

        let listed = service.list(true).await;

        let models = listed
            .models
            .iter()
            .filter(|view| view.provider_id == "openrouter")
            .collect::<Vec<_>>();
        // The model without tool support is not an agent route.
        assert_eq!(models.len(), 1);
        let view = models[0];
        assert_eq!(view.model, "vendor/acme-chat");
        assert_eq!(view.display_name, "Vendor: Acme Chat");
        assert_eq!(view.capabilities.max_input_tokens, Some(180_000));
        assert_eq!(view.capabilities.max_output_tokens, Some(20_000));
        assert_eq!(
            view.input_types,
            Some(vec![api::ModelInputType::Text, api::ModelInputType::Image])
        );
        assert_eq!(view.tools, Some(true));
        assert_eq!(view.released_at, None);
        assert_eq!(view.created_at_ms, Some(1_780_000_000_000));
        let pricing = view.pricing.as_ref().expect("pricing");
        assert_eq!(pricing.input.as_deref(), Some("1"));
        assert_eq!(pricing.output.as_deref(), Some("4"));
        assert_eq!(view.fact_sources, [api::ModelFactSource::Provider]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn model_facts_refuse_a_denied_model_without_contacting_the_provider() {
        let (base_url, requests) = counting_model_list_server(OPENROUTER_LIST).await;
        let service = openrouter_service(
            base_url,
            catalog_with(
                r#"
version: 1
providers:
  openrouter:
    deny: ["vendor/*"]
"#,
            ),
        )
        .await;

        let error = service
            .model_facts(&openrouter_model("vendor/acme-chat"), FactsLookup::Fetch)
            .await
            .expect_err("denied");

        assert_eq!(error.kind, api::AgentApiErrorKind::ModelNotAllowed);
        let refusal = error.model_refusal.expect("refusal");
        assert_eq!(refusal.cause, api::ModelRefusalCause::InDenyList);
        assert_eq!(refusal.reason.as_deref(), Some("vendor/*"));
        assert_eq!(refusal.api_kind, OPENAI_COMPLETIONS_API_KIND);
        assert_eq!(requests.load(Ordering::SeqCst), 0);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn model_facts_refuse_a_model_the_provider_reports_without_tools() {
        let (base_url, _requests) = counting_model_list_server(OPENROUTER_LIST).await;
        let service = openrouter_service(base_url, ModelCatalog::builtin()).await;
        let model = openrouter_model("vendor/no-tools");

        // A gateway check before any listing is cached cannot know.
        service
            .model_facts(&model, FactsLookup::CachedOnly)
            .await
            .expect("unknown tool support is allowed");

        let error = service
            .model_facts(&model, FactsLookup::Fetch)
            .await
            .expect_err("no tools");
        assert_eq!(
            error.model_refusal.expect("refusal").cause,
            api::ModelRefusalCause::NoToolSupport
        );
        // Now cached, the gateway check refuses it too.
        let error = service
            .model_facts(&model, FactsLookup::CachedOnly)
            .await
            .expect_err("cached facts refuse");
        assert_eq!(error.kind, api::AgentApiErrorKind::ModelNotAllowed);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn model_facts_fall_back_to_static_layers_when_discovery_fails() {
        // Nothing listens there: the listing fails.
        let service = openrouter_service(
            "http://127.0.0.1:9/v1".to_owned(),
            catalog_with(
                r#"
version: 1
providers:
  openrouter:
    models:
      vendor/acme-chat: { limits: { input: 50000 } }
"#,
            ),
        )
        .await;

        let resolved = service
            .model_facts(&openrouter_model("vendor/acme-chat"), FactsLookup::Fetch)
            .await
            .expect("a discovery failure never refuses");

        assert_eq!(resolved.input_limit_tokens(), Some(50_000));
        assert_eq!(
            resolved.fact_sources,
            BTreeSet::from([llm_catalog::FactSource::Deployment])
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn model_facts_use_a_listing_up_to_the_facts_max_age() {
        let (base_url, requests) = counting_model_list_server(OPENROUTER_LIST).await;
        let service = openrouter_service(base_url, ModelCatalog::builtin()).await;
        let model = openrouter_model("vendor/acme-chat");

        // Nothing cached yet: a cached-only lookup has no provider facts.
        let cached_only = service
            .model_facts(&model, FactsLookup::CachedOnly)
            .await
            .unwrap();
        assert!(cached_only.fact_sources.is_empty());
        assert_eq!(requests.load(Ordering::SeqCst), 0);

        let first = service
            .model_facts(&model, FactsLookup::Fetch)
            .await
            .unwrap();
        assert_eq!(first.input_limit_tokens(), Some(180_000));
        assert_eq!(requests.load(Ordering::SeqCst), 1);

        // Older than the pickers' TTL, younger than the facts' max age.
        age_listing(&service, "openrouter", MODEL_DISCOVERY_CACHE_TTL * 6).await;
        let second = service
            .model_facts(&model, FactsLookup::Fetch)
            .await
            .unwrap();
        assert_eq!(second, first);
        let cached = service
            .model_facts(&model, FactsLookup::CachedOnly)
            .await
            .unwrap();
        assert_eq!(cached, first);
        assert_eq!(requests.load(Ordering::SeqCst), 1);

        // Past the facts' max age, the list is fetched again; a cached-only
        // lookup still reads the old one meanwhile.
        age_listing(&service, "openrouter", MODEL_FACTS_MAX_AGE).await;
        assert_eq!(
            service
                .model_facts(&model, FactsLookup::CachedOnly)
                .await
                .unwrap(),
            first
        );
        assert_eq!(requests.load(Ordering::SeqCst), 1);
        service
            .model_facts(&model, FactsLookup::Fetch)
            .await
            .unwrap();
        assert_eq!(requests.load(Ordering::SeqCst), 2);
    }

    /// Make the universe's cached listing of `provider_id` look `age` old.
    async fn age_listing(service: &ModelDiscoveryService, provider_id: &str, age: Duration) {
        let slot = service.cache.slot(UNIVERSE, provider_id);
        let mut entry = slot.entry.lock().await;
        let cached = entry.as_mut().expect("a cached listing");
        cached.inserted_at = Instant::now()
            .checked_sub(age)
            .expect("an instant that far back");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn custom_endpoint_discovery_uses_the_provider_row_and_declared_api_kinds() {
        let (base_url, server) = model_list_server().await;
        let endpoint = ModelEndpointConfig {
            base_url: base_url.clone(),
            headers: BTreeMap::from([
                (
                    "x-client".to_owned(),
                    credentials::RequestHeaderValue::Literal {
                        value: "lightspeed".to_owned(),
                    },
                ),
                (
                    "x-api-key".to_owned(),
                    credentials::RequestHeaderValue::Credential {
                        credential_id: credentials::CredentialId::new("cred_router"),
                        vault_id: None,
                    },
                ),
            ]),
            api_kinds: vec![OPENAI_COMPLETIONS_API_KIND.to_owned()],
        };
        let vaults = Arc::new(MemoryVaults::new());
        vaults.attach(UNIVERSE, &[]);
        let own = vaults.memory(UNIVERSE);
        declare_endpoint(&own, "model:ollama", endpoint.clone()).await;
        credentials::SecretStore::put_secret(
            own.secrets.as_ref(),
            credentials::PutSecretRecord {
                secret_id: credentials::SecretId::new("authsec_router"),
                secret_kind: credentials::SECRET_KIND_STATIC_TOKEN.to_owned(),
                value: credentials::SecretValue::new("router-token"),
                created_at_ms: 1,
            },
        )
        .await
        .expect("header secret");
        own.credentials
            .create_credential(credentials::CreateCredentialRecord {
                credential_id: credentials::CredentialId::new("cred_router"),
                provider_id: "static".to_owned(),
                provider_kind: CredentialProviderKind::StaticToken,
                exposure: credentials::CredentialExposure::Brokered,
                created_by: api::Attribution::Local,
                display_name: None,
                subject_hint: None,
                scopes: Vec::new(),
                audience: None,
                access_token_secret: Some(credentials::SecretId::new("authsec_router")),
                refresh_token_secret: None,
                oauth_client: None,
                expires_at_ms: None,
                status: credentials::CredentialStatus::Active,
                metadata: serde_json::Value::Object(Default::default()),
                created_at_ms: 1,
            })
            .await
            .expect("header credential");
        let service = discovery_service(vaults);

        let listings = service.list_custom_providers().await;
        let cached = service.list_custom_providers().await;
        assert_eq!(cached, listings);
        let (models, statuses) = split(&service, listings);

        assert_eq!(models.len(), 1);
        assert_eq!(models[0].provider_id, "ollama");
        assert_eq!(models[0].api_kind, OPENAI_COMPLETIONS_API_KIND);
        assert_eq!(models[0].model, "local-model");
        assert_eq!(statuses.len(), 1);
        assert_eq!(
            statuses[0].credential,
            ModelProviderCredentialStatus::NotRequired
        );
        assert_eq!(
            statuses[0].credential_source,
            ModelProviderCredentialSource::Universe
        );
        assert_eq!(statuses[0].vault, Some(UNIVERSE.to_string()));
        let request = server.await.expect("server").to_ascii_lowercase();
        assert!(request.starts_with("get /v1/models http/1.1"));
        assert!(request.contains("x-client: lightspeed"));
        // Discovery resolves the endpoint's credential header like a model call.
        assert!(request.contains("x-api-key: router-token"));
        assert!(!request.contains("authorization:"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_model_api_key_provider_without_its_key_is_reported_missing() {
        let vaults = Arc::new(MemoryVaults::new());
        vaults.attach(UNIVERSE, &[]);
        let own = vaults.memory(UNIVERSE);
        for (provider_id, endpoint) in [
            // Never contacted: discovery stops at the missing key.
            (
                "model:router",
                Some(ModelEndpointConfig {
                    base_url: "http://127.0.0.1:9/v1".to_owned(),
                    headers: BTreeMap::new(),
                    api_kinds: vec![OPENAI_COMPLETIONS_API_KIND.to_owned()],
                }),
            ),
            ("model:openai", None),
        ] {
            own.providers
                .create_credential_provider(CreateCredentialProviderRecord {
                    provider_id: CredentialProviderId::new(provider_id),
                    display_name: None,
                    config: CredentialProviderConfig::ModelApiKey(credentials::ModelApiKeyConfig {
                        endpoint,
                    }),
                    credential_secret: None,
                    status: CredentialProviderStatus::Active,
                    bindable: None,
                    created_at_ms: 1,
                })
                .await
                .expect("provider row");
        }
        let service = discovery_service(vaults);

        let (models, statuses) = split(&service, service.list_custom_providers().await);
        let openai = service.list_openai().await;
        let builtin = openai.status.clone();

        assert!(models.is_empty() && openai.models.is_empty());
        for (status, provider_id) in [(&statuses[0], "router"), (&builtin, "openai")] {
            assert_eq!(status.provider_id, provider_id);
            assert_eq!(status.credential, ModelProviderCredentialStatus::Missing);
            assert_eq!(
                status.credential_source,
                ModelProviderCredentialSource::Universe
            );
            assert_eq!(status.vault, Some(UNIVERSE.to_string()));
            assert_eq!(
                status.error.as_deref(),
                Some(
                    format!("model provider {provider_id} has no API key yet; set it under Models")
                        .as_str()
                )
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_builtin_provider_in_no_vault_is_listed_missing_without_contacting_it() {
        let vaults = Arc::new(MemoryVaults::new());
        vaults.attach(UNIVERSE, &[]);
        let service = discovery_service(vaults);

        let listed = service.list(true).await;

        assert!(listed.models.is_empty());
        let ids: Vec<_> = listed
            .providers
            .iter()
            .map(|provider| provider.provider_id.as_str())
            .collect();
        assert_eq!(ids, ["openai", "anthropic"]);
        for provider in &listed.providers {
            assert_eq!(provider.credential, ModelProviderCredentialStatus::Missing);
            assert_eq!(
                provider.credential_source,
                ModelProviderCredentialSource::None
            );
            assert_eq!(provider.vault, None);
            // A contacted provider would report its transport failure.
            assert_eq!(
                provider.error.as_deref(),
                Some(
                    format!(
                        "model provider {} is not configured for this universe; add it under Models",
                        provider.provider_id
                    )
                    .as_str()
                )
            );
        }
        let model = ModelSelection {
            api_kind: ProviderApiKind::AnthropicMessages,
            provider_id: ANTHROPIC_PROVIDER_ID.to_owned(),
            model: "claude".to_owned(),
        };
        assert_eq!(service.input_limit(&model).await, None);
        // Facts still come from the static layers.
        let sonnet = ModelSelection {
            model: "claude-sonnet-5".to_owned(),
            ..model
        };
        let resolved = service
            .model_facts(&sonnet, FactsLookup::Fetch)
            .await
            .expect("not refused");
        assert_eq!(
            resolved.fact_sources,
            BTreeSet::from([llm_catalog::FactSource::BuiltIn])
        );
        assert!(resolved.input_limit_tokens().is_some());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn custom_providers_come_from_every_vault_and_the_first_id_wins() {
        let (own_url, own_server) = model_list_server().await;
        let (shared_url, shared_server) = model_list_server().await;
        let endpoint = |base_url: &str| ModelEndpointConfig {
            base_url: base_url.to_owned(),
            headers: BTreeMap::new(),
            api_kinds: vec![OPENAI_COMPLETIONS_API_KIND.to_owned()],
        };
        let vaults = Arc::new(MemoryVaults::new());
        declare_endpoint(&vaults.memory(UNIVERSE), "model:router", endpoint(&own_url)).await;
        let shared = vaults.shared(SHARED, "team");
        // Hidden by the universe's own router; never contacted.
        declare_endpoint(&shared, "model:router", endpoint("http://127.0.0.1:9/v1")).await;
        declare_endpoint(&shared, "model:extra", endpoint(&shared_url)).await;
        vaults.attach(UNIVERSE, &[SHARED]);
        let service = discovery_service(vaults);

        let (models, mut statuses) = split(&service, service.list_custom_providers().await);

        statuses.sort_by(|left, right| left.provider_id.cmp(&right.provider_id));
        let listed: Vec<_> = statuses
            .iter()
            .map(|status| {
                (
                    status.provider_id.as_str(),
                    status.credential_source,
                    status.vault.clone(),
                    status.error.clone(),
                )
            })
            .collect();
        assert_eq!(
            listed,
            [
                (
                    "extra",
                    ModelProviderCredentialSource::Vault,
                    Some(SHARED.to_string()),
                    None
                ),
                (
                    "router",
                    ModelProviderCredentialSource::Universe,
                    Some(UNIVERSE.to_string()),
                    None
                ),
            ]
        );
        assert_eq!(models.len(), 2);
        own_server.await.expect("own endpoint contacted");
        shared_server.await.expect("shared endpoint contacted");
    }
}
