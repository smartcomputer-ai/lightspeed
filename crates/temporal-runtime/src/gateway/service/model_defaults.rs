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
) -> Result<ModelSelection, AgentApiError> {
    let model = match explicit {
        Some(model) => model,
        None => default_model(api::ModelDefaultSlot::AgentRun, universe).await?,
    };
    api::ModelDefaultSlot::AgentRun.validate_model(&model)?;
    api_config::model_selection_from_api(model)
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

impl GatewayAgentApi {
    /// Admit a model a session or run is about to use: refused with
    /// `modelNotAllowed` when the catalog does not allow it, and `effort`
    /// checked against the API kind's vocabulary and the model's own efforts
    /// when they are known. Reads the static catalog layers and provider
    /// facts already cached, never the provider; run preparation checks
    /// again with fresh facts.
    pub(super) async fn admit_model(
        &self,
        model: &ModelSelection,
        effort: Option<&str>,
    ) -> Result<(), AgentApiError> {
        let resolved = self
            .model_discovery
            .model_facts(model, FactsLookup::CachedOnly)
            .await?;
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
    pub(super) async fn validate_model_effort(
        &self,
        model: &ModelSelection,
        effort: Option<&str>,
    ) -> Result<(), AgentApiError> {
        let Some(effort) = effort else {
            return Ok(());
        };
        api_config::validate_reasoning_effort(&model.api_kind, effort)?;
        let resolved = self
            .model_discovery
            .known_facts(&model.provider_id, &model.model, FactsLookup::CachedOnly)
            .await;
        api_config::validate_model_reasoning_effort(
            model,
            effort,
            resolved.facts.reasoning_efforts.as_deref(),
        )
    }

    /// Admit a model selection named by its API kind string, the
    /// transcription kind included: refused when the catalog does not allow
    /// it for that use.
    pub(super) async fn admit_model_config(
        &self,
        model: &ModelConfig,
    ) -> Result<(), AgentApiError> {
        self.model_discovery
            .resolve_route(
                &model.provider_id,
                &model.api_kind,
                &model.model,
                FactsLookup::CachedOnly,
            )
            .await
            .map(drop)
    }

    /// A profile that names a model and an effort: the effort must suit the
    /// model.
    pub(super) async fn validate_profile_model_effort(
        &self,
        document: &api::ProfileDocument,
    ) -> Result<(), AgentApiError> {
        let Some(config) = &document.config else {
            return Ok(());
        };
        let (Some(model), Some(effort)) = (
            &config.model,
            config
                .generation
                .as_ref()
                .and_then(|generation| generation.reasoning_effort.as_deref()),
        ) else {
            return Ok(());
        };
        // A model the profile store refuses is reported by its own checks.
        let Ok(model) = api_config::model_selection_from_api(model.clone()) else {
            return Ok(());
        };
        self.validate_model_effort(&model, Some(effort)).await
    }
}

pub(super) fn current_session_model(
    state: &harness::CoreAgentState,
) -> Result<ModelSelection, AgentApiError> {
    state
        .lifecycle
        .config
        .as_ref()
        .map(|config| config.model.clone())
        .ok_or_else(|| AgentApiError::rejected("session has no configuration"))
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
        assert_eq!(model.api_kind, ProviderApiKind::OpenAiCompletions);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn profile_merge_precedes_universe_resolution() {
        let profile = api::SessionConfig {
            model: Some(route("anthropic", "anthropic:messages", "profile")),
            ..Default::default()
        };
        for explicit in [None, Some(route("local", "openai:completions", "explicit"))] {
            let expected = explicit.clone().or(profile.model.clone()).unwrap();
            let merged = GatewayAgentApi::merge_profile_start_config(
                Some(profile.clone()),
                Some(api::SessionConfig {
                    model: explicit,
                    ..Default::default()
                }),
            )
            .unwrap();
            let model = creation_model(merged.model, async { panic!("merged selection must win") })
                .await
                .unwrap();
            assert_eq!(model.provider_id, expected.provider_id);
            assert_eq!(model.model, expected.model);
        }
    }

    #[test]
    fn applying_sparse_profiles_preserves_model_but_replaces_features() {
        let model =
            api_config::model_selection_from_api(route("local", "openai:completions", "pinned"))
                .unwrap();
        let mut previous =
            harness_session_config_from_api(api::SessionConfig::default(), model.clone()).unwrap();
        previous.features.web = Some(harness::WebFeature {
            version: 1,
            fetch: Some(harness::WebFetchFeature {}),
            search: None,
        });
        let profile = api::ProfileDocument {
            config: Some(api::SessionConfig::default()),
            ..Default::default()
        };
        let applied =
            GatewayAgentApi::profile_intent(&profile, Some(previous.model.clone())).unwrap();
        let config = applied.config.unwrap();
        assert_eq!(config.model, model);
        assert_eq!(config.features.web, None);
        let replaced =
            harness_session_config_from_api(api::SessionConfig::default(), previous.model).unwrap();
        assert_eq!(replaced, config);
        assert!(
            GatewayAgentApi::profile_intent(&profile, None)
                .unwrap()
                .config
                .is_none(),
            "creation already merged its profile configuration"
        );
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
        let existing =
            harness_session_config_from_api(api::SessionConfig::default(), first_model).unwrap();
        first.agent_run = None;
        let error = creation_model(None, async { Ok(first) }).await.unwrap_err();
        assert_eq!(error.kind, AgentApiErrorKind::ModelDefaultUnset);
        assert_eq!(
            error.model_default_slot,
            Some(api::ModelDefaultSlot::AgentRun)
        );
        assert_eq!(existing.model.provider_id, "anthropic");
        assert_eq!(second_model.provider_id, "private");
        let replaced =
            harness_session_config_from_api(api::SessionConfig::default(), existing.model.clone())
                .unwrap();
        assert_eq!(replaced.model, existing.model);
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
