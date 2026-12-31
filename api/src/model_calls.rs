use std::collections::BTreeMap;

use super::*;

/// One question to a model, without an agent or a session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
#[schemars(transform = complete_variants)]
pub struct ModelCallParams {
    pub model: ModelConfig,
    #[serde(flatten)]
    pub call: ModelCallInput,
    /// Settings of this model, as `optionsSchema` of `models/read` describes them. Their
    /// names are the model's own and not in camelCase. One that it doesn't have is refused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<BTreeMap<String, Value>>,
}

/// Repeats the common fields in each variant, so that the clients get a type of its own for
/// each operation.
fn complete_variants(schema: &mut schemars::Schema) {
    let common = schema.clone();
    let Some(variants) = schema.get_mut("oneOf").and_then(Value::as_array_mut) else {
        return;
    };
    for variant in variants {
        if let (Some(fields), Some(common)) = (
            variant.get_mut("properties").and_then(Value::as_object_mut),
            common.get("properties").and_then(Value::as_object),
        ) {
            fields.extend(common.clone());
        }
        if let (Some(required), Some(common)) = (
            variant.get_mut("required").and_then(Value::as_array_mut),
            common.get("required").and_then(Value::as_array),
        ) {
            required.extend(common.clone());
        }
    }
}

/// What the model does, and with what. A model has the `operation` that `models/list` shows.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "operation", content = "input", rename_all = "camelCase")]
pub enum ModelCallInput {
    /// Writes text, or JSON that satisfies a schema.
    Generate(ModelGenerateInput),
    /// Answers bounded questions with probabilities.
    Decide(ModelDecideInput),
    /// Makes images, or edits those that are given.
    Image(ModelImageInput),
    /// Turns speech into text. At most 25 MiB and ten minutes.
    Transcribe(ModelTranscribeInput),
}

/// Text, or a list of parts in the order the model sees them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum ModelContent {
    Text(String),
    Parts(Vec<ModelContentPart>),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum ModelContentPart {
    Text(ModelTextPart),
    Json(ModelJsonPart),
    File(ModelFile),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ModelTextPart {
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ModelJsonPart {
    pub json: Value,
}

/// A stored file: an image, a PDF or text, and audio for `transcribe`. Upload it with
/// `blobs/upload` or `blobs/put` first. It is sent to the provider of the model.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ModelFile {
    pub blob_ref: String,
    /// Only needed for a type that the first bytes don't show.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ModelGenerateInput {
    /// What to do with the content.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    pub content: ModelContent,
    /// JSON Schema of the answer. The response then has `json` instead of `text`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<BTreeMap<String, Value>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ModelDecideInput {
    pub content: ModelContent,
    /// Up to 100, each by a name of the caller's choice, which its answer has too.
    pub questions: BTreeMap<String, ModelQuestion>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "camelCase", deny_unknown_fields)]
pub enum ModelQuestion {
    YesNo {
        question: String,
    },
    Choice {
        question: String,
        /// 2 to 255 names to choose from, each with what it means or null. Offer a way
        /// out, such as `other`.
        choices: BTreeMap<String, Option<String>>,
    },
    Score {
        question: String,
        /// 2 to 10, from the lowest to the highest.
        levels: Vec<String>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ModelImageInput {
    pub prompt: String,
    /// Images to edit or to follow, at most 16.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<ModelFile>,
    /// PNG of the size of the first image. Its transparent parts are what may change. Not
    /// every model takes one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mask: Option<ModelFile>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ModelTranscribeInput {
    pub audio: ModelFile,
    /// Such as `de`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    /// Context that helps with names and terms.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
}

/// The complete answer: one field for its operation, and what the provider counted.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ModelCallResponse {
    /// From `transcribe`, and from `generate` without a schema.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// From `generate` with a schema, which it satisfies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub json: Option<Value>,
    /// From `decide`, by the name of the question.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answers: Option<BTreeMap<String, ModelAnswer>>,
    /// From `image`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub images: Option<Vec<ModelImage>>,
    /// As the provider reports it, in its own words.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Value>,
}

/// The answer to one question. Probabilities are absent if the provider gives none.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum ModelAnswer {
    YesNo(ModelYesNoAnswer),
    Choice(ModelChoiceAnswer),
    Score(ModelScoreAnswer),
    Refused(ModelRefusedAnswer),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ModelYesNoAnswer {
    /// Of yes.
    pub probability: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ModelChoiceAnswer {
    pub choice: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probabilities: Option<BTreeMap<String, f64>>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ModelScoreAnswer {
    /// The average level weighted by probability, counted from 0.
    pub score: f64,
    /// In the order of the levels.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probabilities: Option<Vec<f64>>,
}

/// The model declined this question. The other answers stay valid.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ModelRefusedAnswer {
    /// Always true.
    pub refused: bool,
}

/// An image that the model made. Download it with `blobs/read`. Like every blob that nothing
/// uses, it is removed after a while.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ModelImage {
    pub blob_ref: String,
    pub media_type: String,
    /// A suggestion, such as `image-1.png`.
    pub name: String,
    pub bytes: u64,
    pub width: u32,
    pub height: u32,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_call_is_flat_and_round_trips() {
        let model =
            json!({ "providerId": "openai", "apiKind": "openai:decisions", "model": "router" });
        for value in [
            json!({ "model": model, "operation": "decide", "input": {
                "content": [{ "text": "Look" }, { "json": { "a": 1 } }, { "blobRef": "sha256:0", "mediaType": "image/png" }],
                "questions": {
                    "down": { "type": "yesNo", "question": "Is it down?" },
                    "team": { "type": "choice", "question": "Who?", "choices": { "support": "Access", "other": null } },
                    "urgency": { "type": "score", "question": "How urgent?", "levels": ["later", "now"] }
                }
            } }),
            json!({ "model": model, "operation": "generate", "input": { "content": "Hello", "schema": { "type": "object" } }, "options": { "max_output_tokens": 20 } }),
            json!({ "model": model, "operation": "image", "input": { "prompt": "A fox", "images": [{ "blobRef": "sha256:0" }], "mask": { "blobRef": "sha256:1" } } }),
            json!({ "model": model, "operation": "transcribe", "input": { "audio": { "blobRef": "sha256:0" }, "language": "de" } }),
        ] {
            let params: ModelCallParams = serde_json::from_value(value.clone()).unwrap();
            assert_eq!(serde_json::to_value(params).unwrap(), value);
        }
        for value in [
            json!({ "model": model, "operation": "paint", "input": {} }),
            json!({ "model": model, "operation": "image", "input": { "promt": "A fox" } }),
            json!({ "model": model, "operation": "image", "input": { "prompt": "A fox", "size": 3 } }),
            json!({ "model": model, "input": { "content": "Hello" } }),
        ] {
            assert!(serde_json::from_value::<ModelCallParams>(value).is_err());
        }
    }

    #[test]
    fn an_answer_is_read_as_what_it_is() {
        for value in [
            json!({ "probability": 0.5 }),
            json!({ "choice": "a", "probabilities": { "a": 1.0 } }),
            json!({ "score": 1.5, "probabilities": [0.5, 0.5] }),
            json!({ "refused": true }),
        ] {
            let answer: ModelAnswer = serde_json::from_value(value.clone()).unwrap();
            assert_eq!(serde_json::to_value(answer).unwrap(), value);
        }
    }
}
