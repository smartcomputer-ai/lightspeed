//! The model catalog's facts about a run's model, as the run records them.

use std::collections::BTreeSet;

use harness::{
    CompactionPolicy, ModelInputType, ModelSelection, ModelSettingDefaults, RunModelFacts,
    SessionConfig,
};
use llm_catalog::{CompactionDefault, InputType, ResolvedModel};

/// What run preparation records about `model`, the run's model, in a
/// session configured by `config`.
///
/// A limit the session declares for its own model stands, so none is
/// recorded then. A model default the run could not use (an effort outside
/// the API kind's vocabulary or the model's own efforts, a compaction policy
/// the API kind cannot carry, a zero output limit) is dropped with a warning;
/// a deployment's catalog never fails a run.
pub(crate) fn run_model_facts(
    resolved: &ResolvedModel,
    model: &ModelSelection,
    config: &SessionConfig,
) -> RunModelFacts {
    let facts = &resolved.facts;
    let declared_limit = config.context.input_limit_tokens.is_some() && *model == config.model;
    RunModelFacts {
        input_limit_tokens: if declared_limit {
            None
        } else {
            resolved.input_limit_tokens()
        },
        input_types: facts.input.as_ref().map(input_types),
        model_defaults: ModelSettingDefaults {
            reasoning_effort: facts
                .defaults
                .reasoning_effort
                .clone()
                .filter(|effort| usable_effort(model, effort, facts.reasoning_efforts.as_deref())),
            max_output_tokens: facts.defaults.max_output_tokens.filter(|tokens| {
                let usable = *tokens > 0;
                if !usable {
                    tracing::warn!(
                        provider_id = %model.provider_id,
                        model = %model.model,
                        "model catalog default maxOutputTokens 0 dropped"
                    );
                }
                usable
            }),
            compaction: facts
                .defaults
                .compaction
                .map(compaction_policy)
                .filter(|policy| usable_compaction(model, policy)),
        },
    }
}

/// A described model reads text, whatever else it reads.
fn input_types(input: &BTreeSet<InputType>) -> BTreeSet<ModelInputType> {
    input
        .iter()
        .map(|input| match input {
            InputType::Text => ModelInputType::Text,
            InputType::Image => ModelInputType::Image,
            InputType::Pdf => ModelInputType::Pdf,
        })
        .chain([ModelInputType::Text])
        .collect()
}

fn usable_effort(model: &ModelSelection, effort: &str, model_efforts: Option<&[String]>) -> bool {
    let vocabulary = llm_runtime::params::reasoning_effort_tiers(&model.api_kind);
    let usable = !effort.trim().is_empty()
        && vocabulary.contains(&effort)
        && model_efforts.is_none_or(|efforts| efforts.iter().any(|known| known == effort));
    if !usable {
        tracing::warn!(
            provider_id = %model.provider_id,
            model = %model.model,
            effort,
            "model catalog default reasoningEffort dropped: the model or its API kind does not take it"
        );
    }
    usable
}

fn usable_compaction(model: &ModelSelection, policy: &CompactionPolicy) -> bool {
    match harness::validate_compaction_for_api_kind(policy, &model.api_kind) {
        Ok(()) => true,
        Err(error) => {
            tracing::warn!(
                provider_id = %model.provider_id,
                model = %model.model,
                error = %error,
                "model catalog default compaction dropped"
            );
            false
        }
    }
}

fn compaction_policy(policy: CompactionDefault) -> CompactionPolicy {
    match policy {
        CompactionDefault::Disabled => CompactionPolicy::Disabled,
        CompactionDefault::ProviderTriggered {
            compact_threshold_tokens,
        } => CompactionPolicy::ProviderTriggered {
            compact_threshold_tokens,
        },
        CompactionDefault::ProviderStandalone {
            compact_threshold_tokens,
            target_tokens,
        } => CompactionPolicy::ProviderStandalone {
            compact_threshold_tokens,
            target_tokens,
        },
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use harness::ProviderApiKind;
    use llm_catalog::{CatalogSource, ModelCatalog};

    use super::*;

    fn catalog(text: &str) -> Arc<ModelCatalog> {
        Arc::new(
            ModelCatalog::with_deployment_files(&[CatalogSource {
                name: "site.yaml",
                text,
            }])
            .expect("catalog"),
        )
    }

    fn model(api_kind: ProviderApiKind, model: &str) -> ModelSelection {
        ModelSelection {
            api_kind,
            provider_id: "litellm".to_owned(),
            model: model.to_owned(),
        }
    }

    fn config(model: ModelSelection, input_limit_tokens: Option<u32>) -> SessionConfig {
        SessionConfig {
            model,
            generation: Default::default(),
            limits: Default::default(),
            context: harness::ContextConfig {
                compaction: None,
                input_limit_tokens,
            },
            features: Default::default(),
        }
    }

    #[test]
    fn run_model_facts_drop_a_resolved_limit_the_session_declares() {
        let catalog = catalog(
            "version: 1\nproviders:\n  litellm:\n    models:\n      acme: { limits: { context: 128000 }, input: [text, image] }\n",
        );
        let acme = model(ProviderApiKind::OpenAiCompletions, "acme");
        let resolved = catalog.resolve("litellm", "acme", None);

        let declared = run_model_facts(&resolved, &acme, &config(acme.clone(), Some(64_000)));
        assert_eq!(declared.input_limit_tokens, None);
        assert_eq!(
            declared.input_types,
            Some(BTreeSet::from([
                ModelInputType::Text,
                ModelInputType::Image
            ]))
        );

        let undeclared = run_model_facts(&resolved, &acme, &config(acme.clone(), None));
        assert_eq!(undeclared.input_limit_tokens, Some(128_000));

        // A run that overrides the model learns that model's limit even when
        // the session declares one for its own.
        let other = model(ProviderApiKind::OpenAiCompletions, "other");
        let overridden = run_model_facts(&resolved, &acme, &config(other, Some(64_000)));
        assert_eq!(overridden.input_limit_tokens, Some(128_000));
    }

    #[test]
    fn run_model_facts_drop_defaults_invalid_for_the_api_kind() {
        // Each file entry is valid on its own; merged, acme's default effort
        // is outside its efforts.
        let catalog = catalog(
            r#"
version: 1
models:
  acme:
    defaults:
      reasoningEffort: medium
      compaction: { mode: providerTriggered }
providers:
  litellm:
    models:
      acme:
        reasoningEfforts: [low, high]
      bravo:
        defaults:
          reasoningEffort: ultra
          maxOutputTokens: 4096
          compaction: { mode: providerStandalone, compactThresholdTokens: 100000 }
      charlie:
        reasoningEfforts: [low, high]
        defaults: { reasoningEffort: high, compaction: { mode: providerTriggered } }
"#,
        );
        let completions = |id: &str| model(ProviderApiKind::OpenAiCompletions, id);
        let facts = |resolved: &ResolvedModel, model: ModelSelection| {
            run_model_facts(resolved, &model, &config(model.clone(), None)).model_defaults
        };
        let resolve = |id: &str| catalog.resolve("litellm", id, None);

        // Outside the model's efforts, and provider-triggered compaction on
        // Chat Completions, are dropped.
        assert_eq!(
            facts(&resolve("acme"), completions("acme")),
            ModelSettingDefaults::default()
        );
        // Outside the API kind's vocabulary; the rest stands.
        assert_eq!(
            facts(&resolve("bravo"), completions("bravo")),
            ModelSettingDefaults {
                reasoning_effort: None,
                max_output_tokens: Some(4096),
                compaction: Some(CompactionPolicy::ProviderStandalone {
                    compact_threshold_tokens: Some(100_000),
                    target_tokens: None,
                }),
            }
        );
        // The same kind of defaults suit the Responses API.
        assert_eq!(
            facts(
                &resolve("charlie"),
                model(ProviderApiKind::OpenAiResponses, "charlie")
            ),
            ModelSettingDefaults {
                reasoning_effort: Some("high".to_owned()),
                max_output_tokens: None,
                compaction: Some(CompactionPolicy::ProviderTriggered {
                    compact_threshold_tokens: None,
                }),
            }
        );
        // A zero output limit, which files cannot set, is dropped too.
        let mut zero = resolve("bravo");
        zero.facts.defaults.max_output_tokens = Some(0);
        assert_eq!(facts(&zero, completions("bravo")).max_output_tokens, None);
    }
}
