//! Catalog facts as public API views.

use std::collections::BTreeSet;

use api::{
    ModelApiKindView, ModelCapabilitiesView, ModelFactSource, ModelInputType, ModelPricing,
    ModelRefusalCause, ModelRefusalView, ModelSettingDefaultsView, ModelSource, ModelView,
    ModelVisibility,
};
use llm_catalog::{
    CompactionDefault, FactSource, InputType, ModelRefusal, Pricing, RefusalCause, ResolvedModel,
    SettingDefaults, Visibility,
};

use super::ListedModel;

/// One listed model under one of its API kinds.
pub(super) fn model_view(
    provider_id: &str,
    api_kind: &str,
    listed: &ListedModel,
    resolved: &ResolvedModel,
    fetched_at_ms: i64,
) -> ModelView {
    let facts = &resolved.facts;
    ModelView {
        provider_id: provider_id.to_owned(),
        api_kind: api_kind.to_owned(),
        model: listed.id.clone(),
        display_name: facts
            .name
            .clone()
            .or_else(|| listed.display_name.clone())
            .unwrap_or_else(|| listed.id.clone()),
        capabilities: ModelCapabilitiesView {
            reasoning_efforts: facts.reasoning_efforts.clone(),
            parallel_tool_use: facts.parallel_tool_calls,
            max_output_tokens: facts.limits.output,
            max_input_tokens: resolved.input_limit_tokens().map(u64::from),
        },
        created_at_ms: listed.created_at_ms,
        source: ModelSource::Provider,
        fetched_at_ms,
        input_types: facts.input.as_ref().map(input_types_view),
        tools: facts.tools,
        released_at: facts.released.map(|date| date.to_string()),
        pricing: pricing_view(&facts.pricing),
        visibility: match resolved.visibility() {
            Visibility::Hidden => ModelVisibility::Hidden,
            // Denied models are never listed.
            Visibility::Shown | Visibility::Denied => ModelVisibility::Shown,
        },
        visibility_reason: resolved.visibility_reason().map(str::to_owned),
        defaults: setting_defaults_view(&facts.defaults),
        fact_sources: resolved
            .fact_sources
            .iter()
            .map(|source| match source {
                FactSource::BuiltIn => ModelFactSource::BuiltIn,
                FactSource::Provider => ModelFactSource::Provider,
                FactSource::Deployment => ModelFactSource::Deployment,
            })
            .collect(),
    }
}

/// Input types in the wire order: text, image, pdf.
pub(super) fn input_types_view(input: &BTreeSet<InputType>) -> Vec<ModelInputType> {
    input
        .iter()
        .map(|input| match input {
            InputType::Text => ModelInputType::Text,
            InputType::Image => ModelInputType::Image,
            InputType::Pdf => ModelInputType::Pdf,
        })
        .collect()
}

fn pricing_view(pricing: &Pricing) -> Option<ModelPricing> {
    if pricing.is_empty() {
        return None;
    }
    let price = |value: &Option<llm_catalog::UsdPerMillion>| {
        value.as_ref().map(|value| value.as_str().to_owned())
    };
    Some(ModelPricing {
        input: price(&pricing.input),
        output: price(&pricing.output),
        cache_read: price(&pricing.cache_read),
        cache_write: price(&pricing.cache_write),
    })
}

pub(super) fn setting_defaults_view(defaults: &SettingDefaults) -> ModelSettingDefaultsView {
    ModelSettingDefaultsView {
        reasoning_effort: defaults.reasoning_effort.clone(),
        max_output_tokens: defaults.max_output_tokens,
        compaction: defaults.compaction.map(compaction_policy_view),
    }
}

fn compaction_policy_view(policy: CompactionDefault) -> api::CompactionPolicy {
    match policy {
        CompactionDefault::Disabled => api::CompactionPolicy::Disabled,
        CompactionDefault::ProviderTriggered {
            compact_threshold_tokens,
        } => api::CompactionPolicy::ProviderTriggered {
            compact_threshold_tokens,
        },
        CompactionDefault::ProviderStandalone {
            compact_threshold_tokens,
            target_tokens,
        } => api::CompactionPolicy::ProviderStandalone {
            compact_threshold_tokens,
            target_tokens,
        },
    }
}

/// The reasoning effort vocabulary of each agent API kind: what its adapter
/// can send, offered for models whose own efforts are unknown.
pub(super) fn api_kind_views() -> Vec<ModelApiKindView> {
    [
        harness::ProviderApiKind::OpenAiResponses,
        harness::ProviderApiKind::OpenAiCompletions,
        harness::ProviderApiKind::AnthropicMessages,
    ]
    .iter()
    .map(|api_kind| ModelApiKindView {
        api_kind: api_projection::api_kind_to_str(api_kind).to_owned(),
        reasoning_efforts: super::super::api_config::reasoning_effort_vocabulary(api_kind)
            .iter()
            .map(|effort| (*effort).to_owned())
            .collect(),
    })
    .collect()
}

pub(crate) fn refusal_view(
    provider_id: &str,
    api_kind: &str,
    model: &str,
    refusal: ModelRefusal,
) -> ModelRefusalView {
    let (cause, reason) = match refusal.cause {
        RefusalCause::Denied => (ModelRefusalCause::Denied, refusal.reason),
        RefusalCause::NotInAllowList => (ModelRefusalCause::NotInAllowList, None),
        RefusalCause::InDenyList { pattern } => (ModelRefusalCause::InDenyList, Some(pattern)),
        RefusalCause::NoToolSupport => (ModelRefusalCause::NoToolSupport, None),
    };
    ModelRefusalView {
        provider_id: provider_id.to_owned(),
        api_kind: api_kind.to_owned(),
        model: model.to_owned(),
        cause,
        reason,
    }
}

/// The merged static catalog as the deployment method returns it.
pub(crate) fn model_catalog_view(
    snapshot: llm_catalog::CatalogSnapshot,
) -> api::DeploymentModelCatalogReadResponse {
    let llm_catalog::CatalogSnapshot {
        sources,
        providers,
        models,
    } = snapshot;
    let pattern_list = |list: Option<llm_catalog::SourcedPatterns>| {
        list.map(|list| api::ModelCatalogPatternListView {
            patterns: list.patterns,
            source: list.source,
        })
    };
    api::DeploymentModelCatalogReadResponse {
        sources: sources
            .into_iter()
            .map(|source| api::ModelCatalogSourceView {
                name: source.name,
                kind: match source.kind {
                    llm_catalog::SourceKind::BuiltIn => api::ModelCatalogSourceKind::BuiltIn,
                    llm_catalog::SourceKind::Deployment => api::ModelCatalogSourceKind::Deployment,
                },
                revision: source.revision,
            })
            .collect(),
        providers: providers
            .into_iter()
            .map(|provider| api::ModelCatalogProviderView {
                provider_id: provider.provider_id,
                allow: pattern_list(provider.allow),
                deny: pattern_list(provider.deny),
            })
            .collect(),
        models: models.into_iter().map(catalog_entry_view).collect(),
    }
}

fn catalog_entry_view(entry: llm_catalog::EntrySnapshot) -> api::ModelCatalogEntryView {
    let facts = &entry.facts;
    let (visibility, reason) = match &facts.visibility {
        Some((visibility, reason)) => (
            Some(match visibility {
                Visibility::Shown => api::ModelCatalogVisibility::Shown,
                Visibility::Hidden => api::ModelCatalogVisibility::Hidden,
                Visibility::Denied => api::ModelCatalogVisibility::Denied,
            }),
            reason.clone(),
        ),
        None => (None, None),
    };
    api::ModelCatalogEntryView {
        provider_id: entry.provider_id,
        key: entry.key,
        match_patterns: entry
            .match_
            .into_iter()
            .map(|item| api::ModelCatalogPatternView {
                pattern: item.pattern,
                source: item.source,
            })
            .collect(),
        name: facts.name.clone(),
        released: facts.released.map(|date| date.to_string()),
        limits: (!facts.limits.is_empty()).then_some(api::ModelCatalogLimitsView {
            input: facts.limits.input,
            output: facts.limits.output,
            context: facts.limits.context,
        }),
        input: facts.input.as_ref().map(input_types_view),
        tools: facts.tools,
        parallel_tool_calls: facts.parallel_tool_calls,
        reasoning_efforts: facts.reasoning_efforts.clone(),
        api_kinds: facts.api_kinds.clone(),
        pricing: pricing_view(&facts.pricing),
        visibility,
        reason,
        defaults: setting_defaults_view(&facts.defaults),
        field_sources: entry
            .field_sources
            .into_iter()
            .map(|(path, source)| (path.to_owned(), source))
            .collect(),
    }
}
