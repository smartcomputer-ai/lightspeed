//! Live checks that providers' model lists carry the fields the model catalog
//! reads from them. Each fails naming the field a provider no longer reports.

use llm_clients::anthropic::messages as anthropic;
use llm_clients::openai::model_facts::{DeepSeekModel, OpenRouterModel, usd_per_million_tokens};
use llm_clients::openai::responses::{Client, Config, Model};

mod support;

use support::{env_or_dotenv_var, required_env_or_dotenv_var};

async fn list(base_url: String, api_key: Option<String>) -> Vec<Model> {
    let mut config = match api_key {
        Some(api_key) => Config::new(api_key),
        None => Config::without_api_key(),
    };
    config.base_url = base_url;
    Client::new(config)
        .expect("client")
        .list_models()
        .await
        .expect("model list")
        .parsed
        .data
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "contacts OpenRouter's public model list"]
async fn openrouter_model_list_reports_facts_live() {
    let base_url = env_or_dotenv_var("OPENROUTER_BASE_URL")
        .unwrap_or_else(|_| "https://openrouter.ai/api/v1".to_owned());
    let models = list(base_url, env_or_dotenv_var("OPENROUTER_API_KEY").ok()).await;
    assert!(!models.is_empty(), "OpenRouter listed no models");

    let facts = models
        .iter()
        .map(OpenRouterModel::from_model)
        .collect::<Vec<_>>();
    let count = |present: fn(&OpenRouterModel) -> bool| facts.iter().filter(|f| present(f)).count();
    for (field, present) in [
        (
            "context_length",
            count(|facts| facts.context_length.is_some()),
        ),
        (
            "architecture.input_modalities",
            count(|facts| facts.input_modalities.is_some()),
        ),
        (
            "top_provider.max_completion_tokens",
            count(|facts| facts.max_completion_tokens.is_some()),
        ),
        (
            "supported_parameters",
            count(|facts| facts.supported_parameters.is_some()),
        ),
        (
            "pricing.prompt",
            count(|facts| facts.pricing.prompt.is_some()),
        ),
        (
            "reasoning.supported_efforts",
            count(|facts| facts.supported_efforts.is_some()),
        ),
    ] {
        assert!(
            present > 0,
            "no OpenRouter model reports {field}; update OpenRouterModel"
        );
    }
    assert!(
        facts.iter().any(|facts| facts
            .input_modalities
            .as_ref()
            .is_some_and(|modalities| modalities.iter().any(|modality| modality == "file"))),
        "no OpenRouter model lists the `file` input modality read as PDF input"
    );
    assert!(
        facts.iter().any(|facts| facts
            .supported_parameters
            .as_ref()
            .is_some_and(|parameters| parameters.iter().any(|name| name == "tools"))),
        "no OpenRouter model lists the `tools` parameter"
    );
    for facts in &facts {
        if let Some(prompt) = &facts.pricing.prompt
            && !prompt.starts_with('-')
        {
            assert!(
                usd_per_million_tokens(prompt).is_some(),
                "unreadable OpenRouter price {prompt:?}"
            );
        }
    }
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires DEEPSEEK_API_KEY"]
async fn deepseek_model_list_reports_facts_live() {
    let api_key = required_env_or_dotenv_var(
        "DEEPSEEK_API_KEY",
        "DEEPSEEK_API_KEY must be set in env or root .env to list DeepSeek models",
    );
    let base_url = env_or_dotenv_var("DEEPSEEK_BASE_URL")
        .unwrap_or_else(|_| "https://api.deepseek.com".to_owned());
    let models = list(base_url, Some(api_key)).await;
    assert!(!models.is_empty(), "DeepSeek listed no models");

    // The runtime maps every one of these onto the catalog; each must be
    // reported under the name the reader expects.
    let extra_keys = models
        .iter()
        .flat_map(|model| model.extra.keys().cloned())
        .collect::<std::collections::BTreeSet<_>>();
    let facts = models
        .iter()
        .map(DeepSeekModel::from_model)
        .collect::<Vec<_>>();
    for (model, facts) in models.iter().zip(&facts) {
        assert!(
            facts.name.is_some()
                && facts.context_window.is_some()
                && facts.max_output_tokens.is_some()
                && facts.input_modalities.is_some()
                && facts
                    .effort_levels
                    .as_ref()
                    .is_some_and(|levels| !levels.is_empty()),
            "DeepSeek's {} does not report every fact under the expected names: {facts:?}; it reports {extra_keys:?}",
            model.id
        );
    }
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires ANTHROPIC_API_KEY"]
async fn anthropic_model_list_reports_input_capabilities_live() {
    let api_key = required_env_or_dotenv_var(
        "ANTHROPIC_API_KEY",
        "ANTHROPIC_API_KEY must be set in env or root .env to list Anthropic models",
    );
    let mut config = anthropic::Config::new(api_key);
    if let Ok(base_url) = env_or_dotenv_var("ANTHROPIC_BASE_URL") {
        config.base_url = base_url;
    }
    let models = anthropic::Client::new(config)
        .expect("Anthropic client")
        .list_models()
        .await
        .expect("model list");
    assert!(!models.is_empty(), "Anthropic listed no models");

    let capabilities = models
        .iter()
        .filter_map(|model| model.capabilities.as_ref())
        .collect::<Vec<_>>();
    for (field, present) in [
        (
            "max_input_tokens",
            models
                .iter()
                .filter(|model| model.max_input_tokens.is_some())
                .count(),
        ),
        (
            "max_tokens",
            models
                .iter()
                .filter(|model| model.max_tokens.is_some())
                .count(),
        ),
        (
            "created_at",
            models
                .iter()
                .filter(|model| model.created_at.is_some())
                .count(),
        ),
        (
            "capabilities.image_input",
            capabilities
                .iter()
                .filter(|capabilities| capabilities.image_input.is_some())
                .count(),
        ),
        (
            "capabilities.pdf_input",
            capabilities
                .iter()
                .filter(|capabilities| capabilities.pdf_input.is_some())
                .count(),
        ),
    ] {
        assert!(
            present > 0,
            "no Anthropic model reports {field}; update ModelInfo"
        );
    }
}
