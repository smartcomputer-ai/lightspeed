//! The deployment's static model catalog as administrators read it: the
//! built-in data merged with the deployment's catalog files, and the file
//! that set each part.

use super::*;
use std::collections::BTreeMap;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct DeploymentModelCatalogReadParams {}

/// The model catalog files merged. It is read from the files alone: which
/// models a provider lists, and the facts it reports for them, are not in it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct DeploymentModelCatalogReadResponse {
    /// The files in the order they apply: the built-in files, then the
    /// deployment's files (`LIGHTSPEED_MODEL_CATALOG_FILES`) in the order
    /// given. A later file overrides only the fields it sets.
    pub sources: Vec<ModelCatalogSourceView>,
    /// Providers with an allow or deny list, by lowercase provider id.
    pub providers: Vec<ModelCatalogProviderView>,
    /// Every `models` entry, merged by key (ignoring ASCII case) across the
    /// files: the general entries first, then each provider's entries by
    /// provider id; each group by key.
    pub models: Vec<ModelCatalogEntryView>,
}

/// One catalog file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ModelCatalogSourceView {
    /// The built-in file's name, or the path of a deployment file. Field
    /// sources name files by it.
    pub name: String,
    pub kind: ModelCatalogSourceKind,
    /// The models.dev revision the generated built-in file was made from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum ModelCatalogSourceKind {
    /// Compiled into the runtime.
    BuiltIn,
    /// Named by the deployment.
    Deployment,
}

/// A provider's model policy. A later file replaces a list whole.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ModelCatalogProviderView {
    pub provider_id: String,
    /// When present, only matching models are listed and usable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow: Option<ModelCatalogPatternListView>,
    /// Matching models are never listed and are refused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deny: Option<ModelCatalogPatternListView>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ModelCatalogPatternListView {
    /// Model ids or globs, as written.
    pub patterns: Vec<String>,
    /// The file that set the list.
    pub source: String,
}

/// One key of a catalog `models` mapping after every file is applied.
/// Fields are the catalog file's; an absent field is unknown.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ModelCatalogEntryView {
    /// The provider section the entry is in; absent for a general entry,
    /// which applies whichever provider serves the model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_id: Option<String>,
    /// The model id or glob, as the last file that wrote it spells it.
    pub key: String,
    /// Further ids or globs the entry matches, each with the first file that
    /// listed it. A file's fields apply to the key and the patterns that
    /// file lists.
    #[serde(rename = "match", default, skip_serializing_if = "Vec::is_empty")]
    pub match_patterns: Vec<ModelCatalogPatternView>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Release date, `YYYY-MM-DD`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub released: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limits: Option<ModelCatalogLimitsView>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<Vec<ModelInputType>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parallel_tool_calls: Option<bool>,
    /// Effort values in the provider's vocabulary; empty means no reasoning
    /// control.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_efforts: Option<Vec<String>>,
    /// Absent means every API kind of the provider, and empty that no API kind
    /// serves the model, which is then never listed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_kinds: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pricing: Option<ModelPricing>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visibility: Option<ModelCatalogVisibility>,
    /// Why the model is hidden or denied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "ModelSettingDefaultsView::is_empty")]
    pub defaults: ModelSettingDefaultsView,
    /// The file that set each known field, by catalog file key path such as
    /// `limits.output`, `pricing.cacheRead` or `defaults.reasoningEffort`.
    pub field_sources: BTreeMap<String, String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ModelCatalogPatternView {
    pub pattern: String,
    pub source: String,
}

/// Token limits. `input` is the input limit; `context` is a window shared by
/// input and output.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ModelCatalogLimitsView {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<u64>,
}

/// Whether pickers offer a model. `denied` also refuses it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum ModelCatalogVisibility {
    Shown,
    Hidden,
    Denied,
}
