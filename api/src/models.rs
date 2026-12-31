use super::*;

/// Direct provider model discovery. Results may be served from a brief
/// process-local cache; clients refresh by calling this method.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ModelListParams {
    /// List the models that can be called for this operation. Without it, the list has
    /// what a session configuration or a model default can name: models that run agents,
    /// and models that transcribe.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation: Option<ModelOperation>,
    /// Omit models the catalog marks hidden, also with an `operation`. Otherwise they are
    /// listed with their `visibility`. Models that cannot be used are
    /// omitted from every listing: those that are denied, outside their
    /// provider's allow list or inside its deny list, and, unless `operation`
    /// is given, those without tool support that would have to run an agent.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub selectable_only: bool,
}

/// What a direct call asks of a model. Each API kind serves one operation.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "camelCase")]
pub enum ModelOperation {
    /// Text, or JSON that satisfies a schema.
    Generate,
    /// Bounded questions, answered with probabilities.
    Decide,
    /// Making and editing images.
    Image,
    /// Speech to text.
    Transcribe,
}

/// Names one model of `models/list`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ModelReadParams {
    pub provider_id: String,
    pub api_kind: String,
    pub model: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ModelReadResponse {
    pub model: ModelView,
    /// JSON Schema of the `options` that a direct call of this model takes.
    pub options_schema: serde_json::Value,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ModelCapabilitiesView {
    /// Effort values this model accepts, in the provider's vocabulary, merged
    /// from built-in data, the provider and the deployment. Omitted when
    /// unknown; admission then checks the API kind's vocabulary
    /// (`ModelListResponse.apiKinds`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_efforts: Option<Vec<String>>,
    /// Whether the model can call several tools in one turn. Omitted when
    /// unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parallel_tool_use: Option<bool>,
    /// The merged output limit. Omitted when unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u64>,
    /// The merged input limit. Where only a shared context window is known,
    /// the window less the output limit, which counts for at most a quarter of
    /// the window; the whole window when the output limit is unknown. Omitted
    /// when unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_input_tokens: Option<u64>,
}

/// A model route returned directly by a provider API.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ModelView {
    pub provider_id: String,
    /// Canonical Lightspeed provider API kind, e.g. `openai:responses`.
    pub api_kind: String,
    /// What a direct call through this API kind does. Models that `generate`
    /// also run agents, unless `tools` is false.
    pub operation: ModelOperation,
    pub model: String,
    pub display_name: String,
    pub capabilities: ModelCapabilitiesView,
    /// Provider-reported model creation time. Omitted when the provider does
    /// not expose one; this is distinct from the discovery fetch time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at_ms: Option<i64>,
    /// Where the listing came from. Always `provider`: the catalog describes
    /// listed models and never adds one.
    pub source: ModelSource,
    pub fetched_at_ms: i64,
    /// Input types the model accepts through this API kind, in the order text,
    /// image, pdf, audio. Omitted when unknown, which is not the same as text
    /// only: media for such a model is sent as its API kind's defaults allow.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_types: Option<Vec<ModelInputType>>,
    /// Whether the model supports tool calling. Omitted when unknown, which
    /// counts as supported. A model without it can't run an agent, and is only
    /// listed for an `operation`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<bool>,
    /// Release date (`YYYY-MM-DD`), for sorting and display, from the
    /// provider or the catalog. Distinct from `createdAtMs`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(regex(pattern = r"^\d{4}-\d{2}-\d{2}$"))]
    pub released_at: Option<String>,
    /// Prices this provider charges for the model. Shown only; never totaled
    /// or charged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pricing: Option<ModelPricing>,
    /// `hidden` models are not recommended, such as older ones. They appear
    /// only in listings without `selectableOnly`, and can still be named.
    #[serde(default, skip_serializing_if = "ModelVisibility::is_shown")]
    pub visibility: ModelVisibility,
    /// The operator's reason for the visibility, when given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visibility_reason: Option<String>,
    /// Values a run uses for settings its session and run leave unset.
    #[serde(default, skip_serializing_if = "ModelSettingDefaultsView::is_empty")]
    pub defaults: ModelSettingDefaultsView,
    /// Which layers supplied facts about this model, in the order applied.
    /// For debugging a wrong value.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fact_sources: Vec<ModelFactSource>,
}

/// An input type a model accepts.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "camelCase")]
pub enum ModelInputType {
    Text,
    Image,
    Pdf,
    Audio,
}

/// Whether pickers offer a model. Denied models are never listed, so they
/// have no visibility on the wire.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum ModelVisibility {
    #[default]
    Shown,
    /// Listed only without `selectableOnly`.
    Hidden,
}

impl ModelVisibility {
    pub fn is_shown(&self) -> bool {
        matches!(self, Self::Shown)
    }
}

/// Prices in USD per million tokens, each a non-negative decimal string such
/// as `"2"` or `"0.044"`, with no exponent. Each is omitted when unknown.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ModelPricing {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(regex(pattern = r"^\d+(\.\d+)?$"))]
    pub input: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(regex(pattern = r"^\d+(\.\d+)?$"))]
    pub output: Option<String>,
    /// Price of input tokens read from the provider's prompt cache.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(regex(pattern = r"^\d+(\.\d+)?$"))]
    pub cache_read: Option<String>,
    /// Price of input tokens written to the provider's prompt cache.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(regex(pattern = r"^\d+(\.\d+)?$"))]
    pub cache_write: Option<String>,
}

/// Defaults the model's catalog entry gives for settings a session and run
/// leave unset. Each is omitted when the catalog gives none.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ModelSettingDefaultsView {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compaction: Option<CompactionPolicy>,
}

impl ModelSettingDefaultsView {
    pub fn is_empty(&self) -> bool {
        self.reasoning_effort.is_none()
            && self.max_output_tokens.is_none()
            && self.compaction.is_none()
    }
}

/// A layer of model facts: data built into Lightspeed, what the provider's
/// model list reports, and the deployment's catalog files.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "camelCase")]
pub enum ModelFactSource {
    BuiltIn,
    Provider,
    Deployment,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum ModelSource {
    #[default]
    Provider,
}

/// Best-effort status for one provider. A provider failure does not discard
/// models discovered from other providers.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ModelProviderDiscoveryView {
    pub provider_id: String,
    pub api_kinds: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fetched_at_ms: Option<i64>,
    /// Sanitized Lightspeed error; never a credential, request header, or raw
    /// upstream response body.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Whether a usable credential exists for this provider — a stable signal
    /// for clients (no string matching on `error`).
    pub credential: ModelProviderCredentialStatus,
    /// Which kind of vault the provider record used for this universe
    /// comes from.
    pub credential_source: ModelProviderCredentialSource,
    /// Id of the vault the provider record was found in, the first of the
    /// universe's vaults that has one. Absent when none has.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vault: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum ModelProviderCredentialStatus {
    /// A credential was found and was not rejected by the provider (other
    /// discovery errors, e.g. transport, may still be reported).
    Configured,
    /// No credential: none of the universe's vaults has a record for this
    /// provider, or the record found holds no key.
    Missing,
    /// A credential exists but is unusable (disabled or legacy record) or
    /// was rejected by the provider (HTTP 401/403).
    Invalid,
    /// The provider record explicitly configures an unauthenticated
    /// endpoint, so no credential is expected.
    NotRequired,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum ModelProviderCredentialSource {
    /// A `model:<provider>` record in the universe's own vault.
    Universe,
    /// A `model:<provider>` record in a shared vault attached to the
    /// universe.
    Vault,
    /// No vault of the universe has a record for the provider.
    None,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ModelListResponse {
    #[serde(default)]
    pub models: Vec<ModelView>,
    #[serde(default)]
    pub providers: Vec<ModelProviderDiscoveryView>,
    /// The reasoning effort vocabulary of each agent API kind: what its
    /// adapter can send. Clients offer it for a model whose
    /// `reasoningEfforts` is unknown.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub api_kinds: Vec<ModelApiKindView>,
}

/// One agent API kind and the reasoning effort values its adapter can send.
/// The union over its models, not a claim about any one model.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ModelApiKindView {
    pub api_kind: String,
    #[serde(default)]
    pub reasoning_efforts: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bare_view() -> serde_json::Value {
        serde_json::json!({
            "providerId": "openai",
            "apiKind": "openai:responses",
            "operation": "generate",
            "model": "gpt-6-sol",
            "displayName": "gpt-6-sol",
            "capabilities": {"maxInputTokens": 200000},
            "source": "provider",
            "fetchedAtMs": 1
        })
    }

    #[test]
    fn model_view_from_a_server_without_catalog_facts_parses() {
        let view = serde_json::from_value::<ModelView>(bare_view()).unwrap();
        assert_eq!(view.input_types, None);
        assert_eq!(view.visibility, ModelVisibility::Shown);
        assert!(view.defaults.is_empty());
        assert!(view.fact_sources.is_empty());
        assert_eq!(serde_json::to_value(&view).unwrap(), bare_view());

        let list = serde_json::from_value::<ModelListResponse>(
            serde_json::json!({"models": [bare_view()], "providers": []}),
        )
        .unwrap();
        assert!(list.api_kinds.is_empty());
        assert!(
            serde_json::to_value(&list)
                .unwrap()
                .get("apiKinds")
                .is_none()
        );
    }

    #[test]
    fn pricing_and_sources_use_their_wire_names() {
        let mut view = serde_json::from_value::<ModelView>(bare_view()).unwrap();
        view.released_at = Some("2026-03-05".into());
        view.pricing = Some(ModelPricing {
            input: Some("1.32".into()),
            output: Some("3.96".into()),
            cache_read: Some("0.044".into()),
            cache_write: None,
        });
        view.visibility = ModelVisibility::Hidden;
        view.visibility_reason = Some("Superseded".into());
        view.defaults = ModelSettingDefaultsView {
            reasoning_effort: Some("medium".into()),
            max_output_tokens: None,
            compaction: Some(CompactionPolicy::ProviderStandalone {
                compact_threshold_tokens: None,
                target_tokens: None,
            }),
        };
        view.fact_sources = vec![ModelFactSource::BuiltIn, ModelFactSource::Deployment];
        let json = serde_json::to_value(&view).unwrap();
        assert_eq!(json["releasedAt"], "2026-03-05");
        assert_eq!(json["pricing"]["cacheRead"], "0.044");
        assert!(json["pricing"].get("cacheWrite").is_none());
        assert_eq!(json["visibility"], "hidden");
        assert_eq!(json["visibilityReason"], "Superseded");
        assert_eq!(json["defaults"]["reasoningEffort"], "medium");
        assert_eq!(json["defaults"]["compaction"]["mode"], "providerStandalone");
        assert_eq!(
            json["factSources"],
            serde_json::json!(["builtIn", "deployment"])
        );
        assert_eq!(serde_json::from_value::<ModelView>(json).unwrap(), view);
    }

    #[test]
    fn unknown_input_types_differ_from_text_only() {
        let mut view = serde_json::from_value::<ModelView>(bare_view()).unwrap();
        assert!(
            serde_json::to_value(&view)
                .unwrap()
                .get("inputTypes")
                .is_none()
        );
        view.input_types = Some(vec![ModelInputType::Text]);
        view.tools = Some(true);
        let json = serde_json::to_value(&view).unwrap();
        assert_eq!(json["inputTypes"], serde_json::json!(["text"]));
        assert_eq!(json["tools"], true);
        assert!(ModelInputType::Text < ModelInputType::Image);
        assert!(ModelInputType::Image < ModelInputType::Pdf);
    }
}
