use std::{env, sync::Arc, time::Duration};

use object_store::ObjectStore;
use sqlx::PgPool;
use store_pg::{BlobCache, PgStore, PgStoreConfig, PgStoreError, SchemaStatus, SecretsMasterKey};
use temporal_workflow::{DEFAULT_TASK_QUEUE, bots::DEFAULT_BOTS_TASK_QUEUE};
use uuid::Uuid;

mod object_storage;
mod postgres;
mod runtime_tokens;
pub use runtime_tokens::RuntimeTokens;

pub use postgres::postgres_pool_from_env;

/// Retired deployment model policy must be migrated to universe defaults.
/// Credentials and provider transport still use their existing configuration.
pub fn validate_model_environment() -> anyhow::Result<()> {
    validate_model_environment_with(|name| env::var_os(name).is_some())
}

fn validate_model_environment_with(is_set: impl Fn(&str) -> bool) -> anyhow::Result<()> {
    for name in ["LIGHTSPEED_CHAT_PROVIDER", "LIGHTSPEED_CHAT_MODEL"] {
        if is_set(name) {
            anyhow::bail!(
                "{name} is retired; remove it and configure each universe with `lightspeed model defaults set agent-run --provider <id> --api-kind <kind> --model <model>`"
            );
        }
    }
    Ok(())
}

/// Provider keys the runtime once read as a deployment-wide fallback.
const RETIRED_PROVIDER_KEYS: [&str; 2] = ["OPENAI_API_KEY", "ANTHROPIC_API_KEY"];

/// The retired provider keys present in the process environment. Call it
/// before loading a `.env` file: a development `.env` keeps these keys for
/// the launcher, live tests and evaluation, so only keys an operator put into
/// the runtime's own environment deserve a warning.
pub fn retired_provider_keys_in_process_env() -> Vec<&'static str> {
    RETIRED_PROVIDER_KEYS
        .into_iter()
        .filter(|name| optional_env(name).is_some())
        .collect()
}

/// Log what the environment says about model access that startup does not
/// refuse: provider keys the runtime no longer reads, and a missing secrets
/// master key without which no provider key can be stored.
pub fn warn_about_model_environment(retired_provider_keys: &[&str]) {
    let warnings = model_environment_warnings(|name| {
        if RETIRED_PROVIDER_KEYS.contains(&name) {
            retired_provider_keys.contains(&name)
        } else {
            optional_env(name).is_some()
        }
    });
    for warning in warnings {
        tracing::warn!(target: "temporal_runtime", "{warning}");
    }
}

fn model_environment_warnings(is_set: impl Fn(&str) -> bool) -> Vec<String> {
    let mut warnings = Vec::new();
    for name in RETIRED_PROVIDER_KEYS {
        if is_set(name) {
            warnings.push(format!(
                "{name} is set, but the runtime no longer reads it; declare the provider and its \
                 key in a credential vault: a universe's own (its Models page, or \
                 providers/put) or a shared vault attached to it"
            ));
        }
    }
    if !is_set("LIGHTSPEED_SECRETS_MASTER_KEY") {
        warnings.push(
            "LIGHTSPEED_SECRETS_MASTER_KEY is not set: model provider keys cannot be stored, so \
             no model can be used"
                .to_owned(),
        );
    }
    warnings
}

pub fn universe_id_from_env() -> anyhow::Result<Uuid> {
    let universe_id = env::var("LIGHTSPEED_PG_UNIVERSE_ID")
        .map_err(|_| anyhow::anyhow!("LIGHTSPEED_PG_UNIVERSE_ID must be set"))?;
    Uuid::parse_str(&universe_id)
        .map_err(|error| anyhow::anyhow!("invalid LIGHTSPEED_PG_UNIVERSE_ID: {error}"))
}

/// Local development or configured component authentication. Headers alone
/// never authenticate a caller.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GatewayAuthMode {
    Single { universe_id: Uuid },
    Authenticated { tokens: Arc<RuntimeTokens> },
}

pub fn gateway_auth_mode_from_env() -> anyhow::Result<GatewayAuthMode> {
    if optional_env("LIGHTSPEED_UNIVERSE_AUTO_CREATE").is_some() {
        anyhow::bail!(
            "LIGHTSPEED_UNIVERSE_AUTO_CREATE is retired: universes are created explicitly \
             via deployment/universes/create (or `server universe create`); remove the variable"
        );
    }
    // `single` serves every request as an unauthenticated deployment
    // administrator, so it must be chosen, never fallen into.
    let Some(mode) = optional_env("LIGHTSPEED_AUTH_MODE") else {
        anyhow::bail!(
            "LIGHTSPEED_AUTH_MODE is required: `single` (one universe, no authentication; \
             local development only) or `authenticated` (configured API tokens)"
        );
    };
    match mode.as_str() {
        "single" => Ok(GatewayAuthMode::Single {
            universe_id: universe_id_from_env()?,
        }),
        "authenticated" => Ok(GatewayAuthMode::Authenticated {
            tokens: Arc::new(RuntimeTokens::from_env()?),
        }),
        other => anyhow::bail!(
            "invalid LIGHTSPEED_AUTH_MODE={other:?}; expected single or authenticated; trusted-header and api-key are retired"
        ),
    }
}

/// Default CAS blob-cache budget per process. One default for every role:
/// in `both` mode the gateway and worker share a single cache anyway, and
/// gateway-only deployments that want less set `LIGHTSPEED_BLOB_CACHE_BYTES`.
pub const BLOB_CACHE_DEFAULT_BYTES: u64 = 256 * 1024 * 1024;

/// Blobs larger than this bypass the cache so one media blob cannot flush
/// the working set of small hot blobs (context entries, schemas, prompts).
const BLOB_CACHE_MAX_ENTRY_BYTES: usize = 2 * 1024 * 1024;

/// CAS blob cache from the environment: `LIGHTSPEED_BLOB_CACHE_BYTES`
/// overrides the default; `0` disables caching.
pub fn blob_cache_from_env() -> anyhow::Result<Option<Arc<BlobCache>>> {
    let bytes = match optional_env("LIGHTSPEED_BLOB_CACHE_BYTES") {
        Some(value) => value
            .parse::<u64>()
            .map_err(|error| anyhow::anyhow!("invalid LIGHTSPEED_BLOB_CACHE_BYTES: {error}"))?,
        None => BLOB_CACHE_DEFAULT_BYTES,
    };
    if bytes == 0 {
        return Ok(None);
    }
    Ok(Some(Arc::new(BlobCache::new(
        bytes,
        BLOB_CACHE_MAX_ENTRY_BYTES,
    ))))
}

/// `LIGHTSPEED_LLM_DEBUG_DUMPS`: store every generation's raw provider
/// request and response as unrooted debug blobs. Off unless set to `true`.
pub fn llm_debug_dumps_from_env() -> anyhow::Result<bool> {
    match optional_env("LIGHTSPEED_LLM_DEBUG_DUMPS") {
        None => Ok(false),
        Some(value) => value.parse::<bool>().map_err(|error| {
            anyhow::anyhow!(
                "invalid LIGHTSPEED_LLM_DEBUG_DUMPS={value:?}: {error}; expected true or false"
            )
        }),
    }
}

/// `LIGHTSPEED_ANTHROPIC_THINKING_PREFIX_MISMATCH`: what Anthropic does with
/// preserved thinking after content the provider has already seen changes.
/// `drop_block` (the default) continues without the affected reasoning, so a
/// repaired session never stalls; `error` fails the request, for suites that
/// must catch unintended history edits.
pub fn anthropic_thinking_prefix_mismatch_from_env()
-> anyhow::Result<llm_runtime::ThinkingPrefixMismatch> {
    parse_thinking_prefix_mismatch(
        optional_env("LIGHTSPEED_ANTHROPIC_THINKING_PREFIX_MISMATCH").as_deref(),
    )
}

fn parse_thinking_prefix_mismatch(
    value: Option<&str>,
) -> anyhow::Result<llm_runtime::ThinkingPrefixMismatch> {
    use llm_runtime::ThinkingPrefixMismatch;
    match value {
        None | Some("drop_block") => Ok(ThinkingPrefixMismatch::DropBlock),
        Some("error") => Ok(ThinkingPrefixMismatch::Error),
        Some(value) => Err(anyhow::anyhow!(
            "invalid LIGHTSPEED_ANTHROPIC_THINKING_PREFIX_MISMATCH={value:?}; \
             expected drop_block or error"
        )),
    }
}

/// Default minimum age since a blob's last put before a sweep may collect
/// it. Long enough to cover the longest activity, sub-agent, or environment
/// job that holds a ref before appending it, and a human uploading through
/// the blob API before starting a run.
pub const CAS_SWEEP_DEFAULT_GRACE: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// Blob-collection grace from `LIGHTSPEED_CAS_SWEEP_GRACE_MS`; `None` when
/// the variable is `0`, which disables the sweeper.
pub fn cas_sweep_grace_from_env() -> anyhow::Result<Option<Duration>> {
    let grace_ms = match optional_env("LIGHTSPEED_CAS_SWEEP_GRACE_MS") {
        Some(value) => value
            .parse::<u64>()
            .map_err(|error| anyhow::anyhow!("invalid LIGHTSPEED_CAS_SWEEP_GRACE_MS: {error}"))?,
        None => return Ok(Some(CAS_SWEEP_DEFAULT_GRACE)),
    };
    Ok((grace_ms > 0).then(|| Duration::from_millis(grace_ms)))
}

/// Resolve the Temporal task queue for this deployment: an explicit
/// `LIGHTSPEED_TASK_QUEUE` wins, otherwise the shared deployment queue
/// (`lightspeed-agent`). All universes of a deployment share one queue; the
/// universe-prefixed workflow id keeps their sessions apart. Deployments
/// sharing a Temporal namespace must set distinct explicit queues.
pub fn task_queue_from_env() -> anyhow::Result<String> {
    if let Some(task_queue) = optional_env("LIGHTSPEED_TASK_QUEUE") {
        return Ok(task_queue);
    }
    Ok(DEFAULT_TASK_QUEUE.to_owned())
}

/// Default task queue of the `code` worker role.
pub const DEFAULT_CODE_TASK_QUEUE: &str = "lightspeed-code";

/// Independent interpreter capacity for a code worker process.
pub const DEFAULT_CODE_MAX_CONCURRENT_EXECUTIONS: usize = 4;

/// One Temporal task queue per worker role. The gateway knows all of them
/// because it starts sessions, wakes bot controllers, starts conversations,
/// and installs code workflow recipes; a worker role serves only its own.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskQueues {
    pub sessions: String,
    pub bots: String,
    pub code: String,
}

impl TaskQueues {
    pub fn defaults() -> Self {
        Self {
            sessions: DEFAULT_TASK_QUEUE.to_owned(),
            bots: DEFAULT_BOTS_TASK_QUEUE.to_owned(),
            code: DEFAULT_CODE_TASK_QUEUE.to_owned(),
        }
    }

    /// Every queue derived from one sessions queue name — for tests that
    /// isolate a whole deployment under a random prefix.
    pub fn derived_from(sessions: impl Into<String>) -> Self {
        let sessions = sessions.into();
        Self {
            bots: format!("{sessions}-bots"),
            code: format!("{sessions}-code"),
            sessions,
        }
    }

    pub fn for_role(&self, role: crate::roles::Role) -> Option<&str> {
        match role {
            crate::roles::Role::Gateway | crate::roles::Role::EnvironmentGateway => None,
            crate::roles::Role::Sessions => Some(&self.sessions),
            crate::roles::Role::Bots => Some(&self.bots),
            crate::roles::Role::Code => Some(&self.code),
        }
    }
}

/// `LIGHTSPEED_TASK_QUEUE` (sessions), `LIGHTSPEED_TASK_QUEUE_BOTS`,
/// and `LIGHTSPEED_TASK_QUEUE_CODE`, with deployment defaults.
pub fn task_queues_from_env() -> anyhow::Result<TaskQueues> {
    let defaults = TaskQueues::defaults();
    Ok(TaskQueues {
        sessions: task_queue_from_env()?,
        bots: optional_env("LIGHTSPEED_TASK_QUEUE_BOTS").unwrap_or(defaults.bots),
        code: optional_env("LIGHTSPEED_TASK_QUEUE_CODE").unwrap_or(defaults.code),
    })
}

/// Deployment-scoped storage handles shared by every universe: one Postgres
/// pool, one optional object store, and the per-universe `PgStoreConfig`
/// template (object prefix, secrets master key). Universe-bound `PgStore`
/// instances are stamped out of this via [`DeploymentStores::store_for`].
#[derive(Clone)]
pub struct DeploymentStores {
    changes: Arc<store_pg::changes::ChangeBus>,
    pool: PgPool,
    object_store: Option<Arc<dyn ObjectStore>>,
    object_prefix: Option<String>,
    secrets_master_key: Option<SecretsMasterKey>,
    blob_cache: Option<Arc<BlobCache>>,
}

impl DeploymentStores {
    pub async fn from_env() -> anyhow::Result<Self> {
        let allow_unledgered_schema = allow_unledgered_schema_from_env()?;
        let object_store = object_storage::from_env()?
            .map(|config| config.build())
            .transpose()?;
        let pool = postgres_pool_from_env().await?;
        verify_runtime_schema(&pool, allow_unledgered_schema).await?;
        let secrets_master_key = match optional_env("LIGHTSPEED_SECRETS_MASTER_KEY") {
            Some(master_key) => {
                Some(SecretsMasterKey::from_base64(&master_key).map_err(|error| {
                    anyhow::anyhow!("invalid LIGHTSPEED_SECRETS_MASTER_KEY: {error}")
                })?)
            }
            None => None,
        };
        Ok(Self {
            changes: store_pg::changes::ChangeBus::postgres(pool.clone()),
            pool,
            object_store,
            object_prefix: optional_env("LIGHTSPEED_OBJECT_STORE_PREFIX"),
            secrets_master_key,
            blob_cache: None,
        })
    }

    /// Attach the deployment's shared CAS blob cache. Universe-bound stores
    /// stamped from these deployment stores all share it; entries are keyed
    /// by `(universe_id, blob_ref)`, so tenancy isolation is preserved.
    pub fn with_blob_cache(mut self, blob_cache: Option<Arc<BlobCache>>) -> Self {
        self.blob_cache = blob_cache;
        self
    }

    pub fn evict_universe_blobs(&self, universe_id: Uuid) {
        if let Some(cache) = &self.blob_cache {
            cache.evict_universe(universe_id);
        }
    }

    pub fn changes(&self) -> &Arc<store_pg::changes::ChangeBus> {
        &self.changes
    }

    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    pub fn object_store(&self) -> Option<&Arc<dyn ObjectStore>> {
        self.object_store.as_ref()
    }

    /// Key prefix every object of this deployment lives under; empty when
    /// the bucket is used bare.
    pub fn object_prefix(&self) -> &str {
        self.object_prefix.as_deref().unwrap_or("")
    }

    /// Build the universe-bound store. Does not create the universe row;
    /// callers decide existence policy first (see `UniverseRuntime`).
    pub fn store_for(&self, universe_id: Uuid) -> Arc<PgStore> {
        self.store_for_with_handle(universe_id, None)
    }

    pub fn store_for_with_handle(
        &self,
        universe_id: Uuid,
        universe_handle: Option<String>,
    ) -> Arc<PgStore> {
        let mut config = PgStoreConfig::new(universe_id);
        if let Some(handle) = universe_handle {
            config = config.with_universe_handle(handle);
        }
        if let Some(prefix) = &self.object_prefix {
            config = config.with_object_prefix(prefix.clone());
        }
        if let Some(master_key) = &self.secrets_master_key {
            config = config.with_secrets_master_key(master_key.clone());
        }
        let store = match &self.object_store {
            Some(object_store) => {
                PgStore::with_object_store(self.pool.clone(), object_store.clone(), config)
            }
            None => PgStore::new(self.pool.clone(), config),
        };
        let store = match &self.blob_cache {
            Some(blob_cache) => store.with_blob_cache(blob_cache.clone()),
            None => store,
        };
        Arc::new(store.with_changes(self.changes.clone()))
    }
}

/// Explicit compatibility escape hatch for deployments that provision the
/// Lightspeed tables outside the embedded migrator. It affects runtime startup
/// only: migration and schema diagnostic commands continue to inspect and
/// enforce the ledger normally.
pub fn allow_unledgered_schema_from_env() -> anyhow::Result<bool> {
    optional_env("LIGHTSPEED_ALLOW_UNLEDGERED_SCHEMA")
        .map(|value| {
            value.parse::<bool>().map_err(|error| {
                anyhow::anyhow!(
                    "invalid LIGHTSPEED_ALLOW_UNLEDGERED_SCHEMA={value:?}: {error}; expected true or false"
                )
            })
        })
        .transpose()
        .map(|value| value.unwrap_or(false))
}

async fn verify_runtime_schema(pool: &PgPool, allow_unledgered: bool) -> anyhow::Result<()> {
    if let Some(relations) =
        evaluate_schema_verification(store_pg::verify_schema(pool).await, allow_unledgered)?
    {
        tracing::warn!(
            target: "temporal_runtime",
            tables = ?relations,
            "running with an externally managed, unledgered PostgreSQL schema; Lightspeed cannot verify its compatibility"
        );
    }
    Ok(())
}

fn evaluate_schema_verification(
    result: Result<SchemaStatus, PgStoreError>,
    allow_unledgered: bool,
) -> Result<Option<Vec<String>>, PgStoreError> {
    match result {
        Ok(_) => Ok(None),
        Err(PgStoreError::UnledgeredSchema { relations }) if allow_unledgered => {
            Ok(Some(relations))
        }
        Err(error) => Err(error),
    }
}

/// Single-universe store bound to `LIGHTSPEED_PG_UNIVERSE_ID`. Used by
/// `single`-mode deployments, tests, and tools that operate on one universe.
pub async fn pg_store_from_env() -> anyhow::Result<Arc<PgStore>> {
    let universe_id = universe_id_from_env()?;
    let stores = DeploymentStores::from_env()
        .await?
        .with_blob_cache(blob_cache_from_env()?);
    let store = stores.store_for(universe_id);
    store.ensure_universe().await?;
    Ok(store)
}

/// The environment variable naming the deployment's model catalog files.
pub const MODEL_CATALOG_FILES_ENV: &str = "LIGHTSPEED_MODEL_CATALOG_FILES";

/// The built-in model catalog plus the deployment files named by
/// `LIGHTSPEED_MODEL_CATALOG_FILES`. A file that is missing or invalid fails
/// startup, naming the file and the location in it.
pub fn model_catalog_from_env() -> anyhow::Result<Arc<llm_catalog::ModelCatalog>> {
    model_catalog_from_value(optional_env(MODEL_CATALOG_FILES_ENV).as_deref())
}

/// The catalog for a `LIGHTSPEED_MODEL_CATALOG_FILES` value: a comma-separated
/// list of files and directories, applied in order. A directory contributes
/// its `*.yaml` entries in file-name byte order, skipping names that start
/// with a dot (a mounted ConfigMap's `..data` links) and following symbolic
/// links to regular files.
pub(crate) fn model_catalog_from_value(
    raw: Option<&str>,
) -> anyhow::Result<Arc<llm_catalog::ModelCatalog>> {
    let Some(raw) = raw.filter(|raw| !raw.trim().is_empty()) else {
        return Ok(llm_catalog::ModelCatalog::builtin());
    };
    let paths = catalog_paths(raw)?;
    let mut files = Vec::with_capacity(paths.len());
    for path in &paths {
        let text = std::fs::read_to_string(path).map_err(|error| {
            anyhow::anyhow!(
                "invalid {MODEL_CATALOG_FILES_ENV}: cannot read model catalog file {}: {error}",
                path.display()
            )
        })?;
        files.push((path.display().to_string(), text));
    }
    let sources = files
        .iter()
        .map(|(name, text)| llm_catalog::CatalogSource { name, text })
        .collect::<Vec<_>>();
    let catalog = llm_catalog::ModelCatalog::with_deployment_files(&sources)
        .map_err(|error| anyhow::anyhow!("invalid {MODEL_CATALOG_FILES_ENV}: {error}"))?;
    tracing::info!(
        target: "temporal_runtime",
        files = ?catalog.deployment_files(),
        "model catalog: built-in data plus {} deployment file(s)",
        catalog.deployment_files().len()
    );
    Ok(Arc::new(catalog))
}

fn catalog_paths(raw: &str) -> anyhow::Result<Vec<std::path::PathBuf>> {
    let mut paths = Vec::new();
    for segment in raw.split(',') {
        let segment = segment.trim();
        if segment.is_empty() {
            anyhow::bail!(
                "invalid {MODEL_CATALOG_FILES_ENV}={raw:?}: an entry of the comma-separated list is empty"
            );
        }
        let path = std::path::Path::new(segment);
        let metadata = std::fs::metadata(path).map_err(|error| {
            anyhow::anyhow!(
                "invalid {MODEL_CATALOG_FILES_ENV}: model catalog path {segment}: {error}"
            )
        })?;
        if !metadata.is_dir() {
            paths.push(path.to_path_buf());
            continue;
        }
        let entries = std::fs::read_dir(path).map_err(|error| {
            anyhow::anyhow!(
                "invalid {MODEL_CATALOG_FILES_ENV}: cannot list model catalog directory {segment}: {error}"
            )
        })?;
        let mut files = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|error| {
                anyhow::anyhow!(
                    "invalid {MODEL_CATALOG_FILES_ENV}: cannot list model catalog directory {segment}: {error}"
                )
            })?;
            let name = entry.file_name();
            let bytes = name.as_encoded_bytes();
            if bytes.starts_with(b".") || !bytes.ends_with(b".yaml") {
                continue;
            }
            let entry_path = entry.path();
            // Follow symbolic links: a ConfigMap mounts `name.yaml` as a
            // link into its `..data` directory.
            match std::fs::metadata(&entry_path) {
                Ok(metadata) if metadata.is_file() => files.push(entry_path),
                Ok(_) => {}
                Err(error) => anyhow::bail!(
                    "invalid {MODEL_CATALOG_FILES_ENV}: model catalog file {}: {error}",
                    entry_path.display()
                ),
            }
        }
        if files.is_empty() {
            tracing::info!(
                target: "temporal_runtime",
                directory = segment,
                "model catalog directory has no .yaml files"
            );
        }
        files.sort_by(|left, right| {
            left.file_name()
                .map(std::ffi::OsStr::as_encoded_bytes)
                .cmp(&right.file_name().map(std::ffi::OsStr::as_encoded_bytes))
        });
        paths.extend(files);
    }
    Ok(paths)
}

fn optional_env(key: &str) -> Option<String> {
    env::var(key).ok().filter(|value| !value.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &std::path::Path, text: &str) -> String {
        std::fs::write(path, text).expect("write catalog file");
        path.display().to_string()
    }

    #[test]
    fn catalog_files_unset_means_builtin_only() {
        for raw in [None, Some(""), Some("  ")] {
            let catalog = model_catalog_from_value(raw).expect("built-in catalog");
            assert!(catalog.deployment_files().is_empty());
        }
    }

    #[test]
    fn catalog_files_apply_in_the_order_given() {
        let directory = tempfile::tempdir().unwrap();
        let first = write(
            &directory.path().join("first.yml"),
            "version: 1\nproviders:\n  litellm:\n    models:\n      acme:\n        limits: { context: 100000 }\n        name: First\n",
        );
        let second = write(
            &directory.path().join("second.yaml"),
            "version: 1\nproviders:\n  litellm:\n    models:\n      acme:\n        limits: { context: 200000 }\n",
        );

        let catalog = model_catalog_from_value(Some(&format!(" {first} , {second} "))).unwrap();

        assert_eq!(catalog.deployment_files(), [first, second]);
        let resolved = catalog.resolve("litellm", "acme", None);
        assert_eq!(resolved.input_limit_tokens(), Some(200_000));
        assert_eq!(resolved.facts.name.as_deref(), Some("First"));
    }

    #[test]
    fn catalog_directory_reads_yaml_by_name_and_skips_hidden_entries() {
        let directory = tempfile::tempdir().unwrap();
        let mount = directory.path().join("catalog");
        // A mounted ConfigMap: the files live in a timestamped directory,
        // `..data` links to it, and each key is a link through `..data`.
        let data = mount.join("..2026_12_09_00_00_00.000000001");
        std::fs::create_dir_all(&data).unwrap();
        write(
            &data.join("b.yaml"),
            "version: 1\nmodels:\n  acme:\n    name: B\n",
        );
        write(
            &data.join("a.yaml"),
            "version: 1\nmodels:\n  acme:\n    name: A\n    tools: true\n",
        );
        std::os::unix::fs::symlink(&data, mount.join("..data")).unwrap();
        for name in ["a.yaml", "b.yaml"] {
            std::os::unix::fs::symlink(std::path::Path::new("..data").join(name), mount.join(name))
                .unwrap();
        }
        write(&mount.join(".hidden.yaml"), "not: [valid");
        write(&mount.join("notes.txt"), "not a catalog");
        std::fs::create_dir(mount.join("nested.yaml")).unwrap();

        let catalog = model_catalog_from_value(mount.to_str()).unwrap();

        let names = catalog
            .deployment_files()
            .iter()
            .map(|file| {
                std::path::Path::new(file)
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect::<Vec<_>>();
        assert_eq!(names, ["a.yaml", "b.yaml"]);
        let resolved = catalog.resolve("litellm", "acme", None);
        assert_eq!(resolved.facts.name.as_deref(), Some("B"));
        assert_eq!(resolved.facts.tools, Some(true));
    }

    #[test]
    fn missing_catalog_file_names_its_path() {
        let directory = tempfile::tempdir().unwrap();
        let missing = directory.path().join("missing.yaml");

        let error = model_catalog_from_value(missing.to_str())
            .unwrap_err()
            .to_string();

        assert!(error.contains("LIGHTSPEED_MODEL_CATALOG_FILES"), "{error}");
        assert!(error.contains(&missing.display().to_string()), "{error}");
    }

    #[test]
    fn invalid_catalog_file_names_file_and_location() {
        let directory = tempfile::tempdir().unwrap();
        let path = write(
            &directory.path().join("site.yaml"),
            "version: 1\nmodels:\n  acme:\n    contextWindow: 1000\n",
        );

        let error = model_catalog_from_value(Some(&path))
            .unwrap_err()
            .to_string();

        assert!(error.contains(&format!("{path}:")), "{error}");
        assert!(error.contains("contextWindow"), "{error}");
        assert!(error.contains(":4:") || error.contains(":3:"), "{error}");
    }

    #[test]
    fn a_catalog_file_with_default_models_fails_startup() {
        let directory = tempfile::tempdir().unwrap();
        let path = write(
            &directory.path().join("site.yaml"),
            "version: 1\ndefaultModels:\n  agentRun: { providerId: openai, apiKind: \"openai:responses\", model: gpt-6-sol }\n",
        );

        let error = model_catalog_from_value(Some(&path))
            .unwrap_err()
            .to_string();

        assert!(error.contains(&path), "{error}");
        assert!(error.contains("defaultModels"), "{error}");
        assert!(error.contains("per universe"), "{error}");
    }

    #[test]
    fn empty_path_segment_is_rejected() {
        let directory = tempfile::tempdir().unwrap();
        let path = write(&directory.path().join("a.yaml"), "version: 1\n");

        for raw in [
            format!("{path},,{path}"),
            format!("{path},"),
            format!(",{path}"),
        ] {
            let error = model_catalog_from_value(Some(&raw))
                .unwrap_err()
                .to_string();
            assert!(error.contains("is empty"), "{error}");
        }
    }

    #[test]
    fn code_queue_is_separate_in_default_and_derived_deployments() {
        let defaults = TaskQueues::defaults();
        assert_eq!(
            defaults.for_role(crate::roles::Role::Code),
            Some(DEFAULT_CODE_TASK_QUEUE)
        );
        assert_ne!(defaults.code, defaults.sessions);
        let queues = TaskQueues::derived_from("deployment-session");
        assert_eq!(queues.code, "deployment-session-code");
        assert_ne!(queues.code, queues.bots);
    }

    #[test]
    fn thinking_prefix_mismatch_defaults_to_drop_block() {
        use llm_runtime::ThinkingPrefixMismatch;
        assert_eq!(
            parse_thinking_prefix_mismatch(None).unwrap(),
            ThinkingPrefixMismatch::DropBlock
        );
        assert_eq!(
            parse_thinking_prefix_mismatch(Some("drop_block")).unwrap(),
            ThinkingPrefixMismatch::DropBlock
        );
        assert_eq!(
            parse_thinking_prefix_mismatch(Some("error")).unwrap(),
            ThinkingPrefixMismatch::Error
        );
        assert!(parse_thinking_prefix_mismatch(Some("strict")).is_err());
    }

    #[test]
    fn retired_model_environment_is_rejected_with_a_configuration_action() {
        validate_model_environment_with(|_| false).unwrap();
        // Provider keys in the environment only warn: the development `.env`
        // keeps them for the launcher, live tests and eval.
        validate_model_environment_with(|name| name == "OPENAI_API_KEY").unwrap();
        for name in ["LIGHTSPEED_CHAT_MODEL", "LIGHTSPEED_CHAT_PROVIDER"] {
            let error = validate_model_environment_with(|candidate| candidate == name).unwrap_err();
            assert!(error.to_string().contains(name));
            assert!(error.to_string().contains("model defaults set"));
        }
    }

    #[test]
    fn unledgered_schema_bypass_is_narrow() {
        let relations = vec!["sessions".to_owned(), "universes".to_owned()];
        let accepted = evaluate_schema_verification(
            Err(PgStoreError::UnledgeredSchema {
                relations: relations.clone(),
            }),
            true,
        )
        .expect("explicit bypass accepts an unledgered schema");
        assert_eq!(accepted, Some(relations));

        assert!(matches!(
            evaluate_schema_verification(
                Err(PgStoreError::UnledgeredSchema {
                    relations: vec!["sessions".to_owned()],
                }),
                false,
            ),
            Err(PgStoreError::UnledgeredSchema { .. })
        ));
        assert!(matches!(
            evaluate_schema_verification(
                Err(PgStoreError::MigrationRequired {
                    current_revision: 6,
                    required_revision: 7,
                }),
                true,
            ),
            Err(PgStoreError::MigrationRequired { .. })
        ));
    }

    #[test]
    fn model_environment_warns_about_ignored_keys_and_a_missing_master_key() {
        assert!(
            model_environment_warnings(|name| name == "LIGHTSPEED_SECRETS_MASTER_KEY").is_empty()
        );

        let warnings = model_environment_warnings(|name| {
            matches!(
                name,
                "OPENAI_API_KEY" | "ANTHROPIC_API_KEY" | "LIGHTSPEED_SECRETS_MASTER_KEY"
            )
        });
        assert_eq!(warnings.len(), 2);
        assert!(
            warnings[0].starts_with("OPENAI_API_KEY is set, but the runtime no longer reads it")
        );
        assert!(warnings[1].starts_with("ANTHROPIC_API_KEY is set"));

        let warnings = model_environment_warnings(|_| false);
        assert_eq!(
            warnings,
            [
                "LIGHTSPEED_SECRETS_MASTER_KEY is not set: model provider keys cannot be stored, so \
              no model can be used"
            ]
        );
    }
}
