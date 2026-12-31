//! One request to a provider for one call of a model, apart from any session.
//!
//! [`ModelCaller`] makes exactly one attempt. Whoever calls it decides about another,
//! from [`ModelCallError::retryable`]. It reads no files and stores none: the caller
//! resolves references first and keeps what comes back.

use std::{collections::BTreeMap, sync::Arc, time::Duration};

use harness::ModelInputType;
use llm_clients::{
    EndpointOverride, LlmApiError, RequestAuth, anthropic::messages as am, openai, openrouter,
    transport::HttpClientConfig,
};
use serde_json::{Map, Value, json};
use tools::{
    ToolError,
    model_call::{Answer, ModelCallErrorKind, ModelOperation, Question, check_against},
};

use crate::{ModelProviderResolver, ResolvedModelProvider, resolve_provider_route};

mod decide;
mod failure;
pub use failure::provider_failure;
mod generate;
mod image;
mod parts;
mod schema;
#[cfg(test)]
mod tests;

/// Longest time that one request may take. It ends before the five minutes that a caller
/// gives an attempt, so that the caller learns what happened.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(285);

/// Which model, through which provider and API.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelRoute {
    pub provider_id: String,
    pub api_kind: String,
    pub model: String,
}

/// What is known about the model. Unknown facts are left to the provider.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ModelCallFacts {
    /// Input types it takes. A file of another type is refused before anything is sent.
    pub input_types: Option<Vec<ModelInputType>>,
    pub max_output_tokens: Option<u64>,
    pub reasoning_efforts: Option<Vec<String>>,
    /// The parameters that a provider lists for this one model, in its own words, such as
    /// those of an image model on OpenRouter.
    pub parameters: Option<Value>,
}

/// A part of the content with its file read.
#[derive(Clone, Debug, PartialEq)]
pub enum InputPart {
    Text(String),
    Json(Value),
    File(InputFile),
}

#[derive(Clone, PartialEq, Eq)]
pub struct InputFile {
    pub bytes: Vec<u8>,
    pub media_type: String,
    pub name: Option<String>,
}

impl std::fmt::Debug for InputFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InputFile")
            .field("bytes", &self.bytes.len())
            .field("media_type", &self.media_type)
            .field("name", &self.name)
            .finish()
    }
}

/// Transcription has its own adapter, which the caller reaches directly.
#[derive(Clone, Debug, PartialEq)]
pub enum ModelCallRequest {
    Generate {
        instructions: Option<String>,
        content: Vec<InputPart>,
        schema: Option<Value>,
    },
    Decide {
        content: Vec<InputPart>,
        questions: BTreeMap<String, Question>,
    },
    Image {
        prompt: String,
        images: Vec<InputFile>,
        mask: Option<InputFile>,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct ModelCallReply {
    pub answer: ModelCallAnswer,
    pub usage: Option<Value>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ModelCallAnswer {
    Text(String),
    /// Checked against the schema of the request.
    Json(Value),
    Answers(BTreeMap<String, Answer>),
    Images(Vec<MadeImage>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MadeImage {
    pub bytes: Vec<u8>,
    pub media_type: String,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct ModelCallError {
    pub kind: ModelCallErrorKind,
    pub message: String,
    /// The text that did arrive.
    pub partial_text: Option<String>,
    /// The same request may work a moment later.
    pub retryable: bool,
    pub retry_after: Option<Duration>,
}

impl ModelCallError {
    /// An error that the same request would meet again.
    pub fn new(kind: ModelCallErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            partial_text: None,
            retryable: false,
            retry_after: None,
        }
    }

    fn invalid_request(message: impl Into<String>) -> Self {
        Self::new(ModelCallErrorKind::InvalidRequest, message)
    }

    fn invalid_output(message: impl Into<String>) -> Self {
        Self::new(ModelCallErrorKind::InvalidOutput, message)
    }

    fn with_partial_text(mut self, text: String) -> Self {
        self.partial_text = Some(text).filter(|text| !text.is_empty());
        self
    }
}

/// The API kinds that serve an operation.
pub fn operation_for(api_kind: &str) -> Option<ModelOperation> {
    match api_kind {
        "openai:responses" | "openai:completions" | "anthropic:messages" => {
            Some(ModelOperation::Generate)
        }
        "openai:decisions" | "openrouter:decisions" => Some(ModelOperation::Decide),
        "openai:images" | "openrouter:images" => Some(ModelOperation::Image),
        "openai:audio-transcriptions" => Some(ModelOperation::Transcribe),
        _ => None,
    }
}

/// JSON Schema of the `options` that this model takes, for discovery and for checking
/// them before anything is sent.
pub fn options_schema(route: &ModelRoute, facts: &ModelCallFacts) -> Value {
    let properties = match operation_for(&route.api_kind) {
        Some(ModelOperation::Generate) => generate::options(route, facts),
        Some(ModelOperation::Image) => image::options(route, facts),
        Some(ModelOperation::Decide | ModelOperation::Transcribe) | None => Map::new(),
    };
    json!({ "type": "object", "properties": properties, "additionalProperties": false })
}

#[derive(Clone)]
pub struct ModelCaller {
    providers: Arc<dyn ModelProviderResolver>,
    responses: openai::responses::Client,
    completions: openai::completions::Client,
    messages: am::Client,
    openai_decisions: openai::decisions::Client,
    openai_images: openai::images::Client,
    openrouter_decisions: openrouter::decisions::Client,
    openrouter_images: openrouter::images::Client,
}

impl ModelCaller {
    /// With a client for each API, whose requests always use the credentials of `providers`.
    pub fn new(providers: Arc<dyn ModelProviderResolver>) -> Result<Self, LlmApiError> {
        Self::configured(providers, am::Config::from_env_transport(), REQUEST_TIMEOUT)
    }

    /// The same clients with the credentials of others, such as another universe.
    pub fn with_providers(&self, providers: Arc<dyn ModelProviderResolver>) -> Self {
        Self {
            providers,
            ..self.clone()
        }
    }

    /// Tests choose the address of the Messages client, which no provider record sets, and
    /// a shorter time.
    fn configured(
        providers: Arc<dyn ModelProviderResolver>,
        mut messages: am::Config,
        request_timeout: Duration,
    ) -> Result<Self, LlmApiError> {
        let http = HttpClientConfig {
            request_timeout,
            ..HttpClientConfig::default()
        };
        messages.http = http;
        let mut responses = openai::responses::Config::from_env_transport();
        responses.http = http;
        let mut completions = openai::completions::Config::from_env_transport();
        completions.http = http;
        let mut openai_api = openai::images::Config::from_env_transport();
        openai_api.http = http;
        let mut openrouter_api = openrouter::Config::without_api_key();
        openrouter_api.http = http;
        Ok(Self {
            providers,
            responses: openai::responses::Client::new(responses)?,
            completions: openai::completions::Client::new(completions)?,
            messages: am::Client::new(messages)?,
            openai_decisions: openai::decisions::Client::new(openai_api.clone())?,
            openai_images: openai::images::Client::new(openai_api)?,
            openrouter_decisions: openrouter::decisions::Client::new(openrouter_api.clone())?,
            openrouter_images: openrouter::images::Client::new(openrouter_api)?,
        })
    }

    /// One attempt. `options` are checked against [`options_schema`] here.
    pub async fn call(
        &self,
        route: &ModelRoute,
        facts: &ModelCallFacts,
        request: ModelCallRequest,
        options: &Map<String, Value>,
    ) -> Result<ModelCallReply, ModelCallError> {
        let schema = options_schema(route, facts);
        check_against("options", &schema, &Value::Object(options.clone())).map_err(refused)?;
        let call = Call {
            caller: self,
            route,
            facts,
            options,
        };
        let operation = operation_for(&route.api_kind);
        match request {
            ModelCallRequest::Generate {
                instructions,
                content,
                schema,
            } if operation == Some(ModelOperation::Generate) => {
                generate::call(call, instructions, content, schema).await
            }
            ModelCallRequest::Decide { content, questions }
                if operation == Some(ModelOperation::Decide) =>
            {
                decide::call(call, content, questions).await
            }
            ModelCallRequest::Image {
                prompt,
                images,
                mask,
            } if operation == Some(ModelOperation::Image) => {
                image::call(call, prompt, images, mask).await
            }
            _ => Err(ModelCallError::invalid_request(match operation {
                Some(operation) => format!(
                    "{} can't do this operation; it is for {operation}",
                    route.model
                ),
                None => format!("API kind {} can't be called", route.api_kind),
            })),
        }
    }
}

/// What the shared contract refuses, in its words.
fn refused(error: ToolError) -> ModelCallError {
    ModelCallError::invalid_request(match error {
        ToolError::InvalidRequest { message } => message,
        other => other.to_string(),
    })
}

/// What every operation needs to send its request.
#[derive(Clone, Copy)]
struct Call<'a> {
    caller: &'a ModelCaller,
    route: &'a ModelRoute,
    facts: &'a ModelCallFacts,
    options: &'a Map<String, Value>,
}

impl Call<'_> {
    /// The credential and address of the provider. Asked for last, right before sending.
    async fn provider(&self) -> Result<Provider, ModelCallError> {
        resolve_provider_route(
            self.caller.providers.as_ref(),
            &self.route.provider_id,
            &self.route.api_kind,
        )
        .await
        .map(Provider)
        .map_err(failure::unresolved)
    }

    fn text_option(&self, name: &str) -> Option<String> {
        self.options.get(name)?.as_str().map(str::to_owned)
    }

    /// A whole number, which JSON may also write as `2.0`.
    fn number_option(&self, name: &str) -> Option<u64> {
        let value = self.options.get(name)?;
        value
            .as_u64()
            .or_else(|| value.as_f64().map(|number| number as u64))
    }
}

struct Provider(ResolvedModelProvider);

impl Provider {
    fn auth(&self) -> Option<RequestAuth<'_>> {
        Some(self.0.as_request_auth())
    }

    fn endpoint(&self) -> Option<&EndpointOverride> {
        self.0.endpoint.as_ref().map(|endpoint| &endpoint.transport)
    }
}
