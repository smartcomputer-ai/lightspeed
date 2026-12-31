//! Model facts OpenAI-compatible providers add to `GET /models`.
//!
//! The OpenAI Models API reports identity only, and when a model is shut down. Some compatible providers
//! report more on the same list: limits, input modalities, supported request
//! parameters and prices. These views read those fields from
//! [`Model::extra`] in each provider's own shape, leniently: a field that is
//! missing or of an unexpected type reads as absent, and never fails the
//! listing.

use serde::de::DeserializeOwned;
use serde_json::{Map, Value};

use super::responses::{Client, Model, ModelList};
use crate::{ApiResponse, EndpointOverride, LlmApiError, RequestAuth};

impl Client {
    /// Every model of OpenRouter. Without the parameter, its list only has those that
    /// write text.
    pub async fn list_openrouter_models(
        &self,
        auth: Option<RequestAuth<'_>>,
        endpoint: &EndpointOverride,
    ) -> Result<ApiResponse<ModelList>, LlmApiError> {
        self.get_model_list(
            "models",
            &[("output_modalities", "all")],
            auth,
            Some(endpoint),
        )
        .await
    }

    /// OpenRouter's image models, whose [`image_parameters`] the general list lacks.
    pub async fn list_openrouter_image_models(
        &self,
        auth: Option<RequestAuth<'_>>,
        endpoint: &EndpointOverride,
    ) -> Result<ApiResponse<ModelList>, LlmApiError> {
        self.get_model_list("images/models", &[], auth, Some(endpoint))
            .await
    }
}

/// What an entry of OpenRouter's image models takes, by name: `{type: "enum", values}`,
/// `{type: "range", min, max}` or `{type: "boolean"}`.
pub fn image_parameters(model: &Model) -> Option<Value> {
    field::<Map<String, Value>>(&model.extra, &["supported_parameters"]).map(Value::Object)
}

/// An OpenRouter model object, as its `GET /models` returns it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OpenRouterModel {
    pub name: Option<String>,
    /// The model's context window, in tokens.
    pub context_length: Option<u64>,
    /// `architecture.input_modalities`: `text`, `image`, `file`, `audio`, ...
    pub input_modalities: Option<Vec<String>>,
    /// The paths that serve the model, such as `/api/v1/decisions`.
    pub endpoints: Option<Vec<String>>,
    /// `top_provider.max_completion_tokens`.
    pub max_completion_tokens: Option<u64>,
    /// Request parameters the model accepts, such as `tools` and
    /// `parallel_tool_calls`.
    pub supported_parameters: Option<Vec<String>>,
    /// `reasoning.supported_efforts`, where the list reports one.
    pub supported_efforts: Option<Vec<String>>,
    pub pricing: OpenRouterPricing,
}

/// OpenRouter's prices: USD per token, as decimal strings. A router model
/// reports `-1` for a price it cannot know.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OpenRouterPricing {
    pub prompt: Option<String>,
    pub completion: Option<String>,
    pub input_cache_read: Option<String>,
    pub input_cache_write: Option<String>,
    /// For a token of an image that the model writes.
    pub image_output: Option<String>,
}

impl OpenRouterModel {
    pub fn from_model(model: &Model) -> Self {
        let extra = &model.extra;
        Self {
            name: field(extra, &["name"]),
            context_length: field(extra, &["context_length"]),
            input_modalities: field(extra, &["architecture", "input_modalities"]),
            endpoints: field(extra, &["endpoints"]),
            max_completion_tokens: field(extra, &["top_provider", "max_completion_tokens"]),
            supported_parameters: field(extra, &["supported_parameters"]),
            supported_efforts: field(extra, &["reasoning", "supported_efforts"]),
            pricing: OpenRouterPricing {
                prompt: decimal_field(extra, &["pricing", "prompt"]),
                completion: decimal_field(extra, &["pricing", "completion"]),
                input_cache_read: decimal_field(extra, &["pricing", "input_cache_read"]),
                input_cache_write: decimal_field(extra, &["pricing", "input_cache_write"]),
                image_output: decimal_field(extra, &["pricing", "image_output"]),
            },
        }
    }
}

/// A DeepSeek `GET /models` entry. Besides the id, object and owner,
/// DeepSeek reports its display name, context window, output limit, input
/// modalities and the effort levels it accepts (`effort.supported_levels`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DeepSeekModel {
    pub name: Option<String>,
    /// The model's context window, in tokens, shared by input and output.
    pub context_window: Option<u64>,
    pub max_output_tokens: Option<u64>,
    /// `text`, `image`, ...
    pub input_modalities: Option<Vec<String>>,
    /// `effort.supported_levels`, in DeepSeek's vocabulary (`low`, `high`,
    /// `max`).
    pub effort_levels: Option<Vec<String>>,
}

impl DeepSeekModel {
    pub fn from_model(model: &Model) -> Self {
        let extra = &model.extra;
        Self {
            name: field(extra, &["name"]),
            context_window: field(extra, &["context_window"]),
            max_output_tokens: field(extra, &["max_output_tokens"]),
            input_modalities: field(extra, &["input_modalities"]),
            effort_levels: field(extra, &["effort", "supported_levels"]),
        }
    }
}

/// A price per token, written as a decimal string or number, as a
/// normalized decimal string per million tokens: the decimal point moves six
/// places, so no precision is lost. Negative, malformed and non-finite
/// values are `None`, and so is an exponent beyond any plausible price, which
/// would otherwise expand into that many digits.
pub fn usd_per_million_tokens(per_token: &str) -> Option<String> {
    let text = per_token.trim();
    let (mantissa, exponent) = match text.find(['e', 'E']) {
        Some(index) => (&text[..index], text[index + 1..].parse::<i32>().ok()?),
        None => (text, 0),
    };
    if !(-MAX_PRICE_EXPONENT..=MAX_PRICE_EXPONENT).contains(&exponent) {
        return None;
    }
    let mantissa = mantissa.strip_prefix('+').unwrap_or(mantissa);
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let is_digits = |part: &str| part.bytes().all(|byte| byte.is_ascii_digit());
    if (whole.is_empty() && fraction.is_empty()) || !is_digits(whole) || !is_digits(fraction) {
        return None;
    }
    let digits = format!("{whole}{fraction}");
    // The position of the decimal point within `digits`, after scaling.
    let point = i64::try_from(whole.len()).ok()? + i64::from(exponent) + 6;
    let (whole, fraction) = if point <= 0 {
        let zeros = usize::try_from(-point).ok()?;
        ("0".to_owned(), format!("{}{digits}", "0".repeat(zeros)))
    } else {
        let point = usize::try_from(point).ok()?;
        if point >= digits.len() {
            (
                format!("{digits}{}", "0".repeat(point - digits.len())),
                String::new(),
            )
        } else {
            (digits[..point].to_owned(), digits[point..].to_owned())
        }
    };
    let whole = whole.trim_start_matches('0');
    let whole = if whole.is_empty() { "0" } else { whole };
    let fraction = fraction.trim_end_matches('0');
    Some(if fraction.is_empty() {
        whole.to_owned()
    } else {
        format!("{whole}.{fraction}")
    })
}

/// The largest decimal exponent a per-token price may carry.
const MAX_PRICE_EXPONENT: i32 = 64;

/// The value at `path`, or `None` when it is missing or of another type.
fn field<T: DeserializeOwned>(extra: &Map<String, Value>, path: &[&str]) -> Option<T> {
    let value = lookup(extra, path)?;
    serde_json::from_value(value.clone()).ok()
}

/// A decimal written as a JSON string or number, as text.
fn decimal_field(extra: &Map<String, Value>, path: &[&str]) -> Option<String> {
    match lookup(extra, path)? {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

fn lookup<'a>(extra: &'a Map<String, Value>, path: &[&str]) -> Option<&'a Value> {
    let (first, rest) = path.split_first()?;
    rest.iter()
        .try_fold(extra.get(*first)?, |value, key| value.get(key))
        .filter(|value| !value.is_null())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn model(value: Value) -> Model {
        serde_json::from_value(value).expect("model")
    }

    #[test]
    fn openrouter_model_reads_limits_modalities_parameters_and_prices() {
        let model = model(json!({
            "id": "anthropic/claude-sonnet-5",
            "name": "Anthropic: Claude Sonnet 5",
            "created": 1_780_000_000,
            "context_length": 1_000_000,
            "architecture": {
                "modality": "text+image+file->text",
                "input_modalities": ["text", "image", "file"],
                "output_modalities": ["text"]
            },
            "endpoints": ["/api/v1/chat/completions"],
            "top_provider": { "context_length": 1_000_000, "max_completion_tokens": 64_000 },
            "supported_parameters": ["max_tokens", "tools", "tool_choice", "reasoning"],
            "reasoning": { "supported_efforts": ["low", "medium", "high"] },
            "pricing": {
                "prompt": "0.000003",
                "completion": "0.000015",
                "input_cache_read": "0.0000003",
                "input_cache_write": "0.00000375",
                "image_output": "0.00003"
            }
        }));

        let facts = OpenRouterModel::from_model(&model);

        assert_eq!(
            facts,
            OpenRouterModel {
                name: Some("Anthropic: Claude Sonnet 5".to_owned()),
                context_length: Some(1_000_000),
                input_modalities: Some(["text", "image", "file"].map(str::to_owned).to_vec()),
                endpoints: Some(vec!["/api/v1/chat/completions".to_owned()]),
                max_completion_tokens: Some(64_000),
                supported_parameters: Some(
                    ["max_tokens", "tools", "tool_choice", "reasoning"]
                        .map(str::to_owned)
                        .to_vec()
                ),
                supported_efforts: Some(["low", "medium", "high"].map(str::to_owned).to_vec()),
                pricing: OpenRouterPricing {
                    prompt: Some("0.000003".to_owned()),
                    completion: Some("0.000015".to_owned()),
                    input_cache_read: Some("0.0000003".to_owned()),
                    input_cache_write: Some("0.00000375".to_owned()),
                    image_output: Some("0.00003".to_owned()),
                },
            }
        );
    }

    #[test]
    fn openrouter_fields_of_the_wrong_type_read_as_absent() {
        let list: ModelList = serde_json::from_value(json!({
            "data": [
                {
                    "id": "odd/model",
                    "context_length": "128k",
                    "architecture": { "input_modalities": "text" },
                    "top_provider": null,
                    "supported_parameters": [1, 2],
                    "pricing": { "prompt": true, "completion": 0.000002 }
                },
                { "id": "plain/model" }
            ]
        }))
        .expect("the whole list still decodes");

        let odd = OpenRouterModel::from_model(&list.data[0]);
        assert_eq!(odd.context_length, None);
        assert_eq!(odd.input_modalities, None);
        assert_eq!(odd.max_completion_tokens, None);
        assert_eq!(odd.supported_parameters, None);
        assert_eq!(odd.pricing.prompt, None);
        // A number is read as its decimal text.
        assert_eq!(
            odd.pricing
                .completion
                .as_deref()
                .and_then(usd_per_million_tokens)
                .as_deref(),
            Some("2")
        );
        assert_eq!(
            OpenRouterModel::from_model(&list.data[1]),
            OpenRouterModel::default()
        );
    }

    #[test]
    fn image_parameters_are_the_described_ones() {
        let parameters = json!({ "n": { "type": "range", "min": 1, "max": 4 } });
        assert_eq!(
            image_parameters(&model(
                json!({ "id": "lab/image", "supported_parameters": parameters })
            )),
            Some(parameters)
        );
        assert_eq!(
            image_parameters(&model(
                json!({ "id": "lab/image", "supported_parameters": ["seed"] })
            )),
            None
        );
    }

    #[test]
    fn openrouter_prices_are_per_token_decimal_strings() {
        // The smallest exponent read, scaled by a million.
        let smallest = format!("0.{}1", "0".repeat(57));
        for (per_token, per_million) in [
            ("0.000003", Some("3")),
            ("0.00000375", Some("3.75")),
            ("0.0000003", Some("0.3")),
            ("0", Some("0")),
            ("0.000000044", Some("0.044")),
            ("1", Some("1000000")),
            ("12.5", Some("12500000")),
            ("2.5e-6", Some("2.5")),
            ("3E-7", Some("0.3")),
            (".000001", Some("1")),
            ("-1", None),
            ("-0.000001", None),
            ("", None),
            ("abc", None),
            ("NaN", None),
            ("1.2.3", None),
            ("1e-64", Some(smallest.as_str())),
            ("1e999999999", None),
            ("1e-999999999", None),
        ] {
            assert_eq!(
                usd_per_million_tokens(per_token).as_deref(),
                per_million,
                "{per_token}"
            );
        }
    }

    #[test]
    fn deepseek_model_reads_reported_facts() {
        // An entry without the extra fields reads as reporting nothing.
        let plain =
            model(json!({ "id": "deepseek-v4-pro", "object": "model", "owned_by": "deepseek" }));
        assert_eq!(DeepSeekModel::from_model(&plain), DeepSeekModel::default());

        // An entry as DeepSeek's list returns it.
        let described = model(json!({
            "id": "deepseek-flash",
            "object": "model",
            "owned_by": "deepseek",
            "name": "DeepSeek-V4.1-Flash",
            "context_window": 1_048_576,
            "max_output_tokens": 393_216,
            "input_modalities": ["text", "image"],
            "output_modalities": ["text"],
            "effort": { "supported_levels": ["low", "high", "max"], "default_level": "high" },
            "api_capabilities": { "anthropic_messages": { "tool_update": "addition-only" } }
        }));
        assert_eq!(
            DeepSeekModel::from_model(&described),
            DeepSeekModel {
                name: Some("DeepSeek-V4.1-Flash".to_owned()),
                context_window: Some(1_048_576),
                max_output_tokens: Some(393_216),
                input_modalities: Some(["text", "image"].map(str::to_owned).to_vec()),
                effort_levels: Some(["low", "high", "max"].map(str::to_owned).to_vec()),
            }
        );
    }
}
