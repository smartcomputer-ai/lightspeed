use llm_catalog::ModelUse;
use llm_runtime::calls::ModelRoute;

use super::*;

pub(super) fn map_store_error(error: store_pg::ModelDefaultsStoreError) -> AgentApiError {
    match error {
        store_pg::ModelDefaultsStoreError::Conflict { .. } => {
            AgentApiError::conflict(error.to_string())
        }
        store_pg::ModelDefaultsStoreError::Invalid(error) => error,
        other => AgentApiError::internal(other.to_string()),
    }
}

/// The model a new session uses: the explicit (already profile-merged)
/// selection, else the universe's default. An explicit model never consults
/// the universe's defaults.
pub(super) async fn creation_model(
    explicit: Option<ModelConfig>,
    universe: impl std::future::Future<Output = Result<api::ModelDefaults, AgentApiError>>,
) -> Result<ModelConfig, AgentApiError> {
    let model = match explicit {
        Some(model) => model,
        None => default_model(api::ModelDefaultSlot::AgentRun, universe).await?,
    };
    api::ModelDefaultSlot::AgentRun.validate_model(&model)?;
    api_config::model_selection_from_api(model.clone())?;
    Ok(model)
}

/// The universe's default for `slot`, else `modelDefaultUnset`.
pub(super) async fn default_model(
    slot: api::ModelDefaultSlot,
    universe: impl std::future::Future<Output = Result<api::ModelDefaults, AgentApiError>>,
) -> Result<ModelConfig, AgentApiError> {
    universe
        .await?
        .model(slot)
        .cloned()
        .ok_or_else(|| AgentApiError::model_default_unset(slot))
}

impl ModelDiscoveryService {
    /// Admit a model a session or run is about to use: refused with
    /// `modelNotAllowed` when the catalog does not allow it, and `effort`
    /// checked against the API kind's vocabulary and the model's own efforts
    /// when they are known. Reads the static catalog layers and provider
    /// facts already cached, never the provider; run preparation checks
    /// again with fresh facts.
    pub(super) async fn admit(
        &self,
        model: &ModelSelection,
        effort: Option<&str>,
    ) -> Result<(), AgentApiError> {
        let resolved = self.model_facts(model, FactsLookup::CachedOnly).await?;
        match effort {
            Some(effort) => {
                api_config::validate_reasoning_effort(&model.api_kind, effort)?;
                api_config::validate_model_reasoning_effort(
                    model,
                    effort,
                    resolved.facts.reasoning_efforts.as_deref(),
                )
            }
            None => Ok(()),
        }
    }

    /// `effort` against the API kind's vocabulary and the model's own efforts
    /// when they are known, for a model already in use: the catalog's refusal
    /// is left to run preparation.
    pub(super) async fn validate_effort(
        &self,
        model: &ModelSelection,
        effort: Option<&str>,
    ) -> Result<(), AgentApiError> {
        let Some(effort) = effort else {
            return Ok(());
        };
        api_config::validate_reasoning_effort(&model.api_kind, effort)?;
        let resolved = self
            .known_facts(&model.provider_id, &model.model, FactsLookup::CachedOnly)
            .await;
        api_config::validate_model_reasoning_effort(
            model,
            effort,
            resolved.facts.reasoning_efforts.as_deref(),
        )
    }
}

impl GatewayAgentApi {
    pub(super) async fn admit_model(
        &self,
        model: &ModelSelection,
        effort: Option<&str>,
    ) -> Result<(), AgentApiError> {
        self.model_discovery.admit(model, effort).await
    }

    /// Admit a model for what `slot` uses it for: refused when the catalog
    /// does not allow it.
    pub(super) async fn admit_model_config(
        &self,
        slot: ModelDefaultSlot,
        model: &ModelConfig,
    ) -> Result<(), AgentApiError> {
        let usage = match slot {
            ModelDefaultSlot::AgentRun => ModelUse::Agent,
            ModelDefaultSlot::SpeechToText => ModelUse::Transcribe,
        };
        let route = ModelRoute {
            provider_id: model.provider_id.clone(),
            api_kind: model.api_kind.clone(),
            model: model.model.clone(),
        };
        self.model_discovery
            .resolve_route(usage, &route, FactsLookup::CachedOnly)
            .await
            .map(drop)
    }

    /// A profile that names a model must be one that a session could use: the harness knows
    /// the limits of each API kind, and the effort must suit the model.
    pub(super) async fn validate_profile_model(
        &self,
        document: &api::ProfileDocument,
    ) -> Result<(), AgentApiError> {
        let Some(model) = &document.config.model else {
            return Ok(());
        };
        let resolved = ::profiles::resolve_config(
            &document.config,
            document.environment.as_ref(),
            None,
            &model.route(),
        )
        .map_err(profiles::map_profile_error)?;
        let config = api_config::session_config_from_api(resolved.config)?;
        config
            .validate()
            .map_err(|error| AgentApiError::invalid_request(error.message()))?;
        self.model_discovery
            .validate_effort(&config.model, config.options.reasoning_effort.as_deref())
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn route(provider: &str, kind: &str, model: &str) -> ModelConfig {
        ModelConfig {
            provider_id: provider.into(),
            api_kind: kind.into(),
            model: model.into(),
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn explicit_selection_does_not_read_universe_defaults() {
        let explicit = route("private", "openai:completions", "custom");
        let model = creation_model(Some(explicit), async {
            panic!("explicit model must not read defaults")
        })
        .await
        .unwrap();
        assert_eq!(model.provider_id, "private");
        assert_eq!(model.api_kind, "openai:completions");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn universe_routes_are_independent_and_resolution_is_a_snapshot() {
        let mut first = api::ModelDefaults {
            revision: 1,
            agent_run: Some(route("anthropic", "anthropic:messages", "first")),
            speech_to_text: None,
        };
        let second = api::ModelDefaults {
            revision: 1,
            agent_run: Some(route("private", "openai:completions", "second")),
            speech_to_text: None,
        };
        let first_model = creation_model(None, async { Ok(first.clone()) })
            .await
            .unwrap();
        let second_model = creation_model(None, async { Ok(second) }).await.unwrap();
        first.agent_run = None;
        let error = creation_model(None, async { Ok(first) }).await.unwrap_err();
        assert_eq!(error.kind, AgentApiErrorKind::ModelDefaultUnset);
        assert_eq!(
            error.model_default_slot,
            Some(api::ModelDefaultSlot::AgentRun)
        );
        assert_eq!(first_model.provider_id, "anthropic");
        assert_eq!(second_model.provider_id, "private");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn each_slot_resolves_to_the_universe_default_or_is_unset() {
        let universe = api::ModelDefaults {
            revision: 1,
            agent_run: None,
            speech_to_text: Some(route(
                "openai",
                "openai:audio-transcriptions",
                "universe-stt",
            )),
        };
        let speech = default_model(api::ModelDefaultSlot::SpeechToText, async {
            Ok(universe.clone())
        })
        .await
        .unwrap();
        assert_eq!(speech.model, "universe-stt");
        let error = default_model(api::ModelDefaultSlot::AgentRun, async { Ok(universe) })
            .await
            .unwrap_err();
        assert_eq!(error.kind, AgentApiErrorKind::ModelDefaultUnset);
        assert_eq!(
            error.model_default_slot,
            Some(api::ModelDefaultSlot::AgentRun)
        );
        // A universe read failure is reported as it is.
        let error = creation_model(None, async { Err(AgentApiError::internal("store down")) })
            .await
            .unwrap_err();
        assert_eq!(error.kind, AgentApiErrorKind::Internal);
    }
}
