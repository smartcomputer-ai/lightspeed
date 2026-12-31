//! Facts providers report on their model lists, in the catalog's terms.
//!
//! Which mapping applies is chosen by provider id, as the completions dialect
//! is: the built-in `anthropic` provider, and `openrouter` and `deepseek` as
//! custom providers. OpenAI and generic compatible endpoints report none.

use std::collections::BTreeSet;

use llm_catalog::{
    InputType, LimitFacts, ModelFacts, ModelUse, Pricing, ReleaseDate, UsdPerMillion,
};
use llm_clients::{
    anthropic::messages as anthropic,
    openai::{
        model_facts::{DeepSeekModel, OpenRouterModel},
        responses as openai,
    },
};

use super::ListedModel;

pub(super) const OPENROUTER_PROVIDER_ID: &str = "openrouter";
pub(super) const DEEPSEEK_PROVIDER_ID: &str = "deepseek";

/// Whether the provider's model list reports facts this module maps.
pub(super) fn reports_facts(provider_id: &str) -> bool {
    [
        super::ANTHROPIC_PROVIDER_ID,
        OPENROUTER_PROVIDER_ID,
        DEEPSEEK_PROVIDER_ID,
    ]
    .contains(&provider_id)
}

/// An entry of an OpenAI-compatible model list (OpenAI's own or a custom
/// provider's).
pub(super) fn openai_listed_model(provider_id: &str, model: &openai::Model) -> ListedModel {
    let (reported, image_price) = match provider_id {
        OPENROUTER_PROVIDER_ID => {
            let model = OpenRouterModel::from_model(model);
            (
                openrouter_facts(&model),
                per_million(&model.pricing.image_output),
            )
        }
        DEEPSEEK_PROVIDER_ID => (deepseek_facts(&DeepSeekModel::from_model(model)), None),
        _ => (ModelFacts::default(), None),
    };
    ListedModel {
        id: model.id.clone(),
        image_parameters: None,
        image_price,
        display_name: None,
        // OpenRouter's `created` is when it listed the model, not a release
        // date, so it is never `released`.
        created_at_ms: unix_seconds_to_millis(model.created),
        reported,
    }
}

pub(super) fn anthropic_listed_model(model: anthropic::ModelInfo) -> ListedModel {
    let capabilities = model.capabilities.as_ref();
    let input = capabilities.and_then(|capabilities| {
        let (Some(image), Some(pdf)) = (&capabilities.image_input, &capabilities.pdf_input) else {
            return None;
        };
        let mut input = BTreeSet::from([InputType::Text]);
        if image.supported {
            input.insert(InputType::Image);
        }
        if pdf.supported {
            input.insert(InputType::Pdf);
        }
        Some(input)
    });
    let created_at = model.created_at.as_deref();
    let reported = ModelFacts {
        name: model.display_name.clone(),
        released: created_at
            .and_then(|created_at| created_at.get(..10))
            .and_then(|date| ReleaseDate::parse(date).ok()),
        limits: LimitFacts {
            input: model.max_input_tokens.filter(|tokens| *tokens > 0),
            output: model.max_tokens.filter(|tokens| *tokens > 0),
            context: None,
        },
        input,
        reasoning_efforts: anthropic_reasoning_efforts(capabilities),
        ..ModelFacts::default()
    };
    ListedModel {
        created_at_ms: created_at.and_then(rfc3339_millis),
        display_name: model.display_name,
        image_parameters: None,
        image_price: None,
        id: model.id,
        reported,
    }
}

/// The efforts a Claude model takes, from lowest to highest, when the list
/// reports its effort levels. `none` leads every such list: the Messages
/// adapter can always express it (thinking off, or the closest mode a model
/// offers), and Anthropic's own levels never name it.
pub(super) fn anthropic_reasoning_efforts(
    capabilities: Option<&anthropic::ModelCapabilities>,
) -> Option<Vec<String>> {
    let effort = capabilities?.effort.as_ref()?;
    let levels = [
        ("low", effort.low.as_ref()),
        ("medium", effort.medium.as_ref()),
        ("high", effort.high.as_ref()),
        ("xhigh", effort.xhigh.as_ref()),
        ("max", effort.max.as_ref()),
    ]
    .into_iter()
    .filter_map(|(name, support)| support.filter(|support| support.supported).map(|_| name));
    Some(
        std::iter::once("none")
            .chain(levels)
            .map(str::to_owned)
            .collect(),
    )
}

/// The API kinds that serve a model of OpenRouter, from the paths it reports. An entry
/// without paths is one that writes text, as OpenRouter's plain list has.
fn openrouter_api_kinds(endpoints: Option<&[String]>) -> Vec<String> {
    [
        ("openai:responses", "/api/v1/responses"),
        ("openai:completions", "/api/v1/chat/completions"),
        ("openrouter:decisions", "/api/v1/decisions"),
        ("openrouter:images", "/api/v1/images"),
        (
            "openai:audio-transcriptions",
            "/api/v1/audio/transcriptions",
        ),
    ]
    .into_iter()
    .filter(|(kind, path)| match endpoints {
        Some(endpoints) => endpoints.iter().any(|endpoint| endpoint == path),
        None => ModelUse::Generate.api_kinds().contains(kind),
    })
    .map(|(kind, _)| kind.to_owned())
    .collect()
}

fn per_million(per_token: &Option<String>) -> Option<UsdPerMillion> {
    let price = llm_clients::openai::model_facts::usd_per_million_tokens(per_token.as_deref()?)?;
    UsdPerMillion::parse(&price).ok()
}

fn openrouter_facts(model: &OpenRouterModel) -> ModelFacts {
    let input = model.input_modalities.as_ref().map(|modalities| {
        // A described model reads text, whatever else it lists.
        let mut input = BTreeSet::from([InputType::Text]);
        for modality in modalities {
            match modality.as_str() {
                "image" => {
                    input.insert(InputType::Image);
                }
                "file" => {
                    input.insert(InputType::Pdf);
                }
                "audio" => {
                    input.insert(InputType::Audio);
                }
                _ => {}
            }
        }
        input
    });
    let parameters = model.supported_parameters.as_ref();
    let api_kinds = openrouter_api_kinds(model.endpoints.as_deref());
    let transcribes = api_kinds
        .iter()
        .any(|kind| ModelUse::of_call(kind) == Some(ModelUse::Transcribe));
    let pricing = if transcribes {
        // Priced by the second, not by the token.
        Pricing::default()
    } else {
        Pricing {
            input: per_million(&model.pricing.prompt),
            output: per_million(&model.pricing.completion),
            cache_read: per_million(&model.pricing.input_cache_read),
            cache_write: per_million(&model.pricing.input_cache_write),
        }
    };
    ModelFacts {
        name: model.name.clone(),
        limits: LimitFacts {
            input: None,
            output: model.max_completion_tokens.filter(|tokens| *tokens > 0),
            context: model.context_length.filter(|tokens| *tokens > 0),
        },
        input,
        tools: parameters.map(|parameters| parameters.iter().any(|name| name == "tools")),
        // A list without it says nothing about parallel calls.
        parallel_tool_calls: parameters
            .is_some_and(|parameters| parameters.iter().any(|name| name == "parallel_tool_calls"))
            .then_some(true),
        reasoning_efforts: model.supported_efforts.clone().map(lowest_first),
        api_kinds: Some(api_kinds),
        pricing,
        ..ModelFacts::default()
    }
}

/// DeepSeek's window is shared by input and output, so it is the context
/// limit, not the input limit. Its effort levels omit `none`, which the
/// adapter sends as `thinking: disabled`; every DeepSeek model takes it.
fn deepseek_facts(model: &DeepSeekModel) -> ModelFacts {
    let input = model.input_modalities.as_ref().map(|modalities| {
        let mut input = BTreeSet::from([InputType::Text]);
        if modalities.iter().any(|modality| modality == "image") {
            input.insert(InputType::Image);
        }
        input
    });
    let reasoning_efforts = model.effort_levels.as_ref().map(|levels| {
        std::iter::once("none".to_owned())
            .chain(levels.iter().filter(|level| *level != "none").cloned())
            .collect()
    });
    ModelFacts {
        name: model.name.clone(),
        limits: LimitFacts {
            input: None,
            output: model.max_output_tokens.filter(|tokens| *tokens > 0),
            context: model.context_window.filter(|tokens| *tokens > 0),
        },
        input,
        reasoning_efforts,
        ..ModelFacts::default()
    }
}

/// Effort levels from lowest to highest, the order every picker shows; a
/// level outside the usual ladder keeps its place after them.
fn lowest_first(mut efforts: Vec<String>) -> Vec<String> {
    const LADDER: [&str; 7] = ["none", "minimal", "low", "medium", "high", "xhigh", "max"];
    efforts.sort_by_key(|effort| {
        LADDER
            .iter()
            .position(|level| level == effort)
            .unwrap_or(LADDER.len())
    });
    efforts
}

pub(super) fn unix_seconds_to_millis(seconds: Option<i64>) -> Option<i64> {
    seconds?.checked_mul(1_000)
}

fn rfc3339_millis(value: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|time| time.timestamp_millis())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn anthropic_effort_normalization_keeps_provider_vocabulary() {
        let capabilities = anthropic::ModelCapabilities {
            effort: Some(anthropic::EffortCapability {
                low: Some(anthropic::CapabilitySupport { supported: true }),
                medium: Some(anthropic::CapabilitySupport { supported: false }),
                high: Some(anthropic::CapabilitySupport { supported: true }),
                max: Some(anthropic::CapabilitySupport { supported: true }),
                xhigh: Some(anthropic::CapabilitySupport { supported: true }),
            }),
            ..Default::default()
        };
        assert_eq!(
            anthropic_reasoning_efforts(Some(&capabilities)),
            Some(
                ["none", "low", "high", "xhigh", "max"]
                    .map(str::to_owned)
                    .to_vec()
            )
        );
        // A model that reports effort levels but supports none of them still
        // takes `none`; one that reports nothing about effort is unknown.
        let no_levels = anthropic::ModelCapabilities {
            effort: Some(anthropic::EffortCapability::default()),
            ..Default::default()
        };
        assert_eq!(
            anthropic_reasoning_efforts(Some(&no_levels)),
            Some(vec!["none".to_owned()])
        );
        assert_eq!(
            anthropic_reasoning_efforts(Some(&anthropic::ModelCapabilities::default())),
            None
        );
    }

    #[test]
    fn anthropic_listing_reports_limits_input_types_and_release_date() {
        let info: anthropic::ModelInfo = serde_json::from_value(json!({
            "id": "claude-sonnet-5",
            "display_name": "Claude Sonnet 5",
            "created_at": "2026-02-17T00:00:00Z",
            "max_input_tokens": 1_000_000,
            "max_tokens": 128_000,
            "capabilities": {
                "image_input": { "supported": true },
                "pdf_input": { "supported": true },
                "effort": { "high": { "supported": true } }
            }
        }))
        .unwrap();

        let listed = anthropic_listed_model(info);

        assert_eq!(listed.id, "claude-sonnet-5");
        assert_eq!(listed.display_name.as_deref(), Some("Claude Sonnet 5"));
        assert_eq!(listed.created_at_ms, Some(1_771_286_400_000));
        let facts = &listed.reported;
        assert_eq!(facts.name.as_deref(), Some("Claude Sonnet 5"));
        assert_eq!(
            facts.released,
            Some(ReleaseDate::parse("2026-02-17").unwrap())
        );
        assert_eq!(facts.limits.input, Some(1_000_000));
        assert_eq!(facts.limits.output, Some(128_000));
        assert_eq!(
            facts.input,
            Some(BTreeSet::from([
                InputType::Text,
                InputType::Image,
                InputType::Pdf
            ]))
        );
        assert_eq!(
            facts.reasoning_efforts,
            Some(vec!["none".to_owned(), "high".to_owned()])
        );

        // Input types stay unknown unless both are reported.
        let partial: anthropic::ModelInfo = serde_json::from_value(json!({
            "id": "claude",
            "capabilities": { "image_input": { "supported": true } }
        }))
        .unwrap();
        assert_eq!(anthropic_listed_model(partial).reported.input, None);
    }

    #[test]
    fn openrouter_listing_maps_its_model_object() {
        let model: openai::Model = serde_json::from_value(json!({
            "id": "openai/gpt-6-sol",
            "name": "OpenAI: GPT-6 Sol",
            "created": 1_780_000_000,
            "context_length": 400_000,
            "architecture": { "input_modalities": ["text", "image", "file", "audio"] },
            "top_provider": { "max_completion_tokens": 128_000 },
            "supported_parameters": ["tools", "tool_choice", "parallel_tool_calls"],
            "reasoning": { "supported_efforts": ["max", "xhigh", "high", "medium", "low"] },
            "pricing": { "prompt": "0.0000025", "completion": "0.00002", "input_cache_read": "-1" }
        }))
        .unwrap();

        let listed = openai_listed_model(OPENROUTER_PROVIDER_ID, &model);

        assert_eq!(listed.created_at_ms, Some(1_780_000_000_000));
        let facts = &listed.reported;
        assert_eq!(facts.released, None);
        assert_eq!(facts.name.as_deref(), Some("OpenAI: GPT-6 Sol"));
        assert_eq!(facts.limits.context, Some(400_000));
        assert_eq!(facts.limits.output, Some(128_000));
        assert_eq!(
            facts.input,
            Some(BTreeSet::from([
                InputType::Text,
                InputType::Image,
                InputType::Pdf,
                InputType::Audio
            ]))
        );
        // Without paths, it is an entry of the list of models that write text.
        assert_eq!(
            facts.api_kinds,
            Some(
                ["openai:responses", "openai:completions"]
                    .map(str::to_owned)
                    .to_vec()
            )
        );
        assert_eq!(facts.tools, Some(true));
        assert_eq!(facts.parallel_tool_calls, Some(true));
        // OpenRouter lists efforts highest first; pickers read lowest first.
        assert_eq!(
            facts.reasoning_efforts,
            Some(
                ["low", "medium", "high", "xhigh", "max"]
                    .map(str::to_owned)
                    .to_vec()
            )
        );
        assert_eq!(facts.pricing.input.as_ref().unwrap().as_str(), "2.5");
        assert_eq!(facts.pricing.output.as_ref().unwrap().as_str(), "20");
        assert_eq!(facts.pricing.cache_read, None);

        let without_tools: openai::Model = serde_json::from_value(json!({
            "id": "vendor/plain",
            "supported_parameters": ["max_tokens"]
        }))
        .unwrap();
        let facts = openai_listed_model(OPENROUTER_PROVIDER_ID, &without_tools).reported;
        assert_eq!(facts.tools, Some(false));
        assert_eq!(facts.parallel_tool_calls, None);

        // Another compatible provider's extra fields are not read.
        assert!(openai_listed_model("litellm", &model).reported.is_empty());
    }

    #[test]
    fn deepseek_listing_maps_its_model_object() {
        let model: openai::Model = serde_json::from_value(json!({
            "id": "deepseek-flash",
            "object": "model",
            "owned_by": "deepseek",
            "name": "DeepSeek-V4.1-Flash",
            "context_window": 1_048_576,
            "max_output_tokens": 393_216,
            "input_modalities": ["text", "image"],
            "output_modalities": ["text"],
            "effort": { "supported_levels": ["low", "high", "max"], "default_level": "high" }
        }))
        .unwrap();

        let facts = openai_listed_model(DEEPSEEK_PROVIDER_ID, &model).reported;

        assert_eq!(facts.name.as_deref(), Some("DeepSeek-V4.1-Flash"));
        // A shared window is the context limit, never the input limit.
        assert_eq!(facts.limits.input, None);
        assert_eq!(facts.limits.context, Some(1_048_576));
        assert_eq!(facts.limits.output, Some(393_216));
        assert_eq!(
            facts.input,
            Some(BTreeSet::from([InputType::Text, InputType::Image]))
        );
        // `none` turns thinking off on every DeepSeek model.
        assert_eq!(
            facts.reasoning_efforts,
            Some(["none", "low", "high", "max"].map(str::to_owned).to_vec())
        );
        assert_eq!(facts.tools, None);

        // A text-only model, and an entry that reports nothing.
        let text_only: openai::Model = serde_json::from_value(json!({
            "id": "deepseek-v4-pro",
            "input_modalities": ["text"]
        }))
        .unwrap();
        let facts = openai_listed_model(DEEPSEEK_PROVIDER_ID, &text_only).reported;
        assert_eq!(facts.input, Some(BTreeSet::from([InputType::Text])));
        assert_eq!(facts.reasoning_efforts, None);
        let plain: openai::Model =
            serde_json::from_value(json!({ "id": "deepseek-v4-pro" })).unwrap();
        assert!(
            openai_listed_model(DEEPSEEK_PROVIDER_ID, &plain)
                .reported
                .is_empty()
        );
    }
}
