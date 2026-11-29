//! Native OpenAI Chat Completions-compatible API client.
//!
//! API reference:
//! - <https://developers.openai.com/api/reference/resources/chat/subresources/completions>

use crate::SseEvent;
use crate::error::{ConfigurationError, DecodeError, LlmApiError, ProviderHttpError, StreamError};
use crate::transport::http::{join_url, normalize_base_url};
use crate::transport::sse::{ByteStream, SseByteStream, is_complete_json};
use crate::transport::{
    ApiResponse, ApiStreamEvent, EndpointOverride, HeaderSnapshot, HttpClient, HttpClientConfig,
};
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, HeaderValue};
use reqwest::{Method, Url};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

pub const API_KIND: &str = "openai:completions";
const DEFAULT_BASE_URL: &str = "https://api.openai.com/v1";

#[derive(Clone, Debug, PartialEq)]
pub struct Config {
    /// Default API key for every request. `None` builds a client that can
    /// only send requests carrying a per-request key.
    pub api_key: Option<String>,
    pub base_url: String,
    pub organization: Option<String>,
    pub project: Option<String>,
    pub http: HttpClientConfig,
}

impl Config {
    pub fn new(api_key: impl Into<String>) -> Self {
        let mut config = Self::without_api_key();
        config.api_key = Some(api_key.into());
        config
    }

    pub fn without_api_key() -> Self {
        Self {
            api_key: None,
            base_url: DEFAULT_BASE_URL.to_string(),
            organization: None,
            project: None,
            http: HttpClientConfig::default(),
        }
    }

    pub fn from_env() -> Result<Self, LlmApiError> {
        let api_key = std::env::var("OPENAI_API_KEY").map_err(|_| {
            ConfigurationError::new("OPENAI_API_KEY must be set for openai:completions")
        })?;
        if api_key.trim().is_empty() {
            return Err(ConfigurationError::new("OPENAI_API_KEY is set but empty").into());
        }
        Ok(Self::new(api_key).with_env_overrides())
    }

    /// Like [`Config::from_env`], but tolerates a missing or empty key so
    /// requests can authenticate through a universe-owned provider row.
    pub fn from_env_allow_missing_key() -> Self {
        let mut config = match std::env::var("OPENAI_API_KEY") {
            Ok(api_key) if !api_key.trim().is_empty() => Self::new(api_key),
            _ => Self::without_api_key(),
        };
        config = config.with_env_overrides();
        config
    }

    fn with_env_overrides(mut self) -> Self {
        super::config::apply_env_overrides(
            &mut self.base_url,
            &mut self.organization,
            &mut self.project,
            |name| std::env::var(name).ok(),
        );
        self
    }
}

#[derive(Clone, Debug)]
pub struct Client {
    http: HttpClient,
    base_url: Url,
    completions_url: Url,
    models_url: Url,
    auth: Option<HeaderValue>,
}

impl Client {
    pub fn new(config: Config) -> Result<Self, LlmApiError> {
        let base_url = normalize_base_url(&config.base_url)?;
        let completions_url = join_url(&base_url, "chat/completions")?;
        let models_url = join_url(&base_url, "models")?;
        let auth = config
            .api_key
            .as_deref()
            .map(bearer_auth_value)
            .transpose()?;
        let mut headers = super::config::default_headers(
            config.organization.as_deref(),
            config.project.as_deref(),
        )?;
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));

        Ok(Self {
            base_url,
            http: HttpClient::with_headers(config.http, headers)?,
            completions_url,
            models_url,
            auth,
        })
    }

    fn auth_header(
        &self,
        auth: Option<crate::RequestAuth<'_>>,
        endpoint: Option<&EndpointOverride>,
    ) -> Result<HeaderValue, LlmApiError> {
        match auth {
            Some(crate::RequestAuth::None) => Err(ConfigurationError::new(
                "anonymous auth must be sent through an explicit endpoint override",
            )
            .into()),
            Some(crate::RequestAuth::ApiKey(value)) | Some(crate::RequestAuth::Bearer(value)) => {
                bearer_auth_value(value)
            }
            Some(crate::RequestAuth::ScopedBearer(bearer)) => {
                let target = endpoint.map_or(&self.base_url, EndpointOverride::base_url);
                bearer_auth_value(bearer.token_for(target)?)
            }
            None => self.auth.clone().ok_or_else(|| {
                ConfigurationError::new(
                    "no OpenAI API key configured for this client and no per-request auth provided",
                )
                .into()
            }),
        }
    }

    fn transport_auth_header(
        &self,
        auth: Option<crate::RequestAuth<'_>>,
        endpoint: Option<&EndpointOverride>,
    ) -> Result<Option<HeaderValue>, LlmApiError> {
        match auth {
            Some(crate::RequestAuth::None) if endpoint.is_some() => Ok(None),
            Some(crate::RequestAuth::None) => Err(ConfigurationError::new(
                "anonymous auth requires an explicit endpoint override",
            )
            .into()),
            other => self.auth_header(other, endpoint).map(Some),
        }
    }

    pub async fn create(
        &self,
        request: CreateCompletionRequest,
    ) -> Result<ApiResponse<Completion>, LlmApiError> {
        self.create_with_auth(request, None).await
    }

    pub async fn create_with_auth(
        &self,
        request: CreateCompletionRequest,
        auth: Option<crate::RequestAuth<'_>>,
    ) -> Result<ApiResponse<Completion>, LlmApiError> {
        self.create_with_transport(request, auth, None).await
    }

    pub async fn create_with_transport(
        &self,
        request: CreateCompletionRequest,
        auth: Option<crate::RequestAuth<'_>>,
        endpoint: Option<&EndpointOverride>,
    ) -> Result<ApiResponse<Completion>, LlmApiError> {
        let response = self.post_completion(request, auth, endpoint, false).await?;
        let status = response.status();
        let headers = HeaderSnapshot::from_headermap(response.headers());
        let body = response
            .text()
            .await
            .map_err(|err| self.http.transport_error(err))?;
        parse_json_response(status, headers, body, "OpenAI completion")
    }

    async fn post_completion(
        &self,
        mut request: CreateCompletionRequest,
        auth: Option<crate::RequestAuth<'_>>,
        endpoint: Option<&EndpointOverride>,
        stream: bool,
    ) -> Result<reqwest::Response, LlmApiError> {
        request.stream = Some(stream);
        if stream && request.stream_options.is_none() {
            // Usage arrives only when asked for, in a chunk after the last choice.
            request.stream_options = Some(StreamOptions {
                include_usage: Some(true),
                include_obfuscation: None,
                extra: BTreeMap::new(),
            });
        }
        let auth = self.transport_auth_header(auth, endpoint)?;
        let mut request_builder = self.http.request_with_endpoint(
            Method::POST,
            self.completions_url.clone(),
            "chat/completions",
            endpoint,
        )?;
        if let Some(auth) = auth {
            request_builder = request_builder.header(AUTHORIZATION, auth);
        }
        request_builder
            .json(&request)
            .send()
            .await
            .map_err(|err| self.http.transport_error(err))
    }

    /// Stream one completion. An error status, or a compatible endpoint that
    /// answers with a complete JSON completion, comes back as
    /// [`GenerationResponse::Complete`]; fold a stream with
    /// [`CompletionAccumulator`].
    pub async fn generate_stream(
        &self,
        request: CreateCompletionRequest,
        auth: Option<crate::RequestAuth<'_>>,
        endpoint: Option<&EndpointOverride>,
    ) -> Result<GenerationResponse, LlmApiError> {
        let response = self.post_completion(request, auth, endpoint, true).await?;
        let status = response.status();
        let headers = HeaderSnapshot::from_headermap(response.headers());
        if is_complete_json(&response) {
            let body = response
                .text()
                .await
                .map_err(|err| self.http.transport_error(err))?;
            return Ok(GenerationResponse::Complete(Box::new(parse_json_response(
                status,
                headers,
                body,
                "OpenAI completion",
            )?)));
        }
        Ok(GenerationResponse::Streaming {
            stream: Box::new(CompletionStream::new(Box::pin(response.bytes_stream()))),
            accumulator: CompletionAccumulator::new(status.as_u16(), headers),
        })
    }

    pub async fn list_models(&self) -> Result<ApiResponse<ModelList>, LlmApiError> {
        self.list_models_with_auth(None).await
    }

    pub async fn list_models_with_auth(
        &self,
        auth: Option<crate::RequestAuth<'_>>,
    ) -> Result<ApiResponse<ModelList>, LlmApiError> {
        self.list_models_with_transport(auth, None).await
    }

    pub async fn list_models_with_transport(
        &self,
        auth: Option<crate::RequestAuth<'_>>,
        endpoint: Option<&EndpointOverride>,
    ) -> Result<ApiResponse<ModelList>, LlmApiError> {
        let auth = self.transport_auth_header(auth, endpoint)?;
        let mut request_builder = self.http.request_with_endpoint(
            Method::GET,
            self.models_url.clone(),
            "models",
            endpoint,
        )?;
        if let Some(auth) = auth {
            request_builder = request_builder.header(AUTHORIZATION, auth);
        }
        let response = request_builder
            .send()
            .await
            .map_err(|err| self.http.transport_error(err))?;
        let status = response.status();
        let headers = HeaderSnapshot::from_headermap(response.headers());
        let body = response
            .text()
            .await
            .map_err(|err| self.http.transport_error(err))?;
        parse_json_response(status, headers, body, "OpenAI model list")
    }

    pub async fn stream(
        &self,
        request: CreateCompletionRequest,
    ) -> Result<CompletionStream, LlmApiError> {
        let response = self.post_completion(request, None, None, true).await?;
        let status = response.status();
        let headers = HeaderSnapshot::from_headermap(response.headers());
        if !status.is_success() {
            let body = response
                .text()
                .await
                .map_err(|err| self.http.transport_error(err))?;
            return Err(parse_provider_http_error(status, headers, body).into());
        }

        Ok(CompletionStream::new(Box::pin(response.bytes_stream())))
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CreateCompletionRequest {
    pub model: String,
    pub messages: Vec<CompletionMessage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<CompletionTool>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<CompletionToolChoice>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub response_format: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_completion_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parallel_tool_calls: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub store: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service_tier: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream_options: Option<StreamOptions>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<BTreeMap<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    /// Routes requests sharing a prefix to the same cache; OpenAI's prompt
    /// cache is automatic but best-effort without it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_cache_key: Option<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl CreateCompletionRequest {
    pub fn user_text(model: impl Into<String>, text: impl Into<String>) -> Self {
        Self {
            model: model.into(),
            messages: vec![CompletionMessage::user(text)],
            ..Self::default()
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct StreamOptions {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub include_usage: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub include_obfuscation: Option<bool>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CompletionMessage {
    pub role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<CompletionMessageContent>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<CompletionToolCall>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refusal: Option<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl CompletionMessage {
    pub fn user(text: impl Into<String>) -> Self {
        Self {
            role: "user".to_string(),
            content: Some(CompletionMessageContent::Text(text.into())),
            ..Self::default()
        }
    }

    pub fn text(&self) -> String {
        match &self.content {
            Some(CompletionMessageContent::Text(text)) => text.clone(),
            Some(CompletionMessageContent::Parts(parts)) => parts
                .iter()
                .filter_map(|part| part.text.as_deref())
                .collect::<Vec<_>>()
                .join(""),
            None => String::new(),
        }
    }

    /// Provider-native reasoning fields that must be replayed with an
    /// assistant message during tool loops. DeepSeek uses
    /// `reasoning_content`; OpenRouter may return `reasoning` and/or the
    /// structured `reasoning_details` array.
    pub fn reasoning_state(&self) -> BTreeMap<String, Value> {
        ["reasoning_content", "reasoning", "reasoning_details"]
            .into_iter()
            .filter_map(|key| {
                self.extra
                    .get(key)
                    .cloned()
                    .map(|value| (key.to_owned(), value))
            })
            .collect()
    }

    /// Provider-native output annotations, including OpenAI web citations.
    pub fn annotations(&self) -> Option<&Value> {
        self.extra.get("annotations")
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum CompletionMessageContent {
    Text(String),
    Parts(Vec<CompletionContent>),
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CompletionContent {
    #[serde(rename = "type")]
    pub r#type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refusal: Option<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CompletionTool {
    #[serde(rename = "type")]
    pub r#type: CompletionToolType,
    pub function: CompletionFunction,
}

impl CompletionTool {
    pub fn function(name: impl Into<String>, parameters: Value) -> Self {
        Self {
            r#type: CompletionToolType::Function,
            function: CompletionFunction {
                name: name.into(),
                description: None,
                parameters: Some(parameters),
                strict: None,
                extra: BTreeMap::new(),
            },
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompletionToolType {
    Function,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CompletionFunction {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parameters: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub strict: Option<bool>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum CompletionToolChoice {
    Mode(CompletionToolChoiceMode),
    Function {
        r#type: CompletionToolType,
        function: CompletionToolChoiceFunction,
    },
    Raw(Value),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompletionToolChoiceMode {
    Auto,
    Required,
    None,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompletionToolChoiceFunction {
    pub name: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Completion {
    pub id: String,
    #[serde(default)]
    pub object: Option<String>,
    #[serde(default)]
    pub created: Option<u64>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub choices: Vec<CompletionChoice>,
    #[serde(default)]
    pub usage: Option<CompletionUsage>,
    #[serde(default)]
    pub system_fingerprint: Option<String>,
    #[serde(default)]
    pub service_tier: Option<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl Completion {
    pub fn output_text(&self) -> String {
        self.choices
            .iter()
            .filter_map(|choice| choice.message.as_ref())
            .map(CompletionMessage::text)
            .collect::<Vec<_>>()
            .join("")
    }

    pub fn tool_calls(&self) -> impl Iterator<Item = CompletionToolCallRef<'_>> {
        self.choices
            .iter()
            .filter_map(|choice| choice.message.as_ref())
            .flat_map(|message| message.tool_calls.iter().flatten())
            .filter_map(CompletionToolCallRef::from_call)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CompletionChoice {
    pub index: u64,
    #[serde(default)]
    pub message: Option<CompletionMessage>,
    #[serde(default)]
    pub finish_reason: Option<String>,
    #[serde(default)]
    pub logprobs: Option<Value>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CompletionToolCall {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(rename = "type")]
    pub r#type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub function: Option<CompletionFunctionCall>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index: Option<u64>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CompletionFunctionCall {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub arguments: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CompletionToolCallRef<'a> {
    pub id: Option<&'a str>,
    pub name: &'a str,
    pub arguments: &'a str,
}

impl<'a> CompletionToolCallRef<'a> {
    fn from_call(call: &'a CompletionToolCall) -> Option<Self> {
        let function = call.function.as_ref()?;
        Some(Self {
            id: call.id.as_deref(),
            name: function.name.as_deref()?,
            arguments: function.arguments.as_deref().unwrap_or(""),
        })
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CompletionUsage {
    #[serde(default)]
    pub prompt_tokens: Option<u64>,
    #[serde(default)]
    pub completion_tokens: Option<u64>,
    #[serde(default)]
    pub total_tokens: Option<u64>,
    #[serde(default)]
    pub prompt_tokens_details: Option<Value>,
    #[serde(default)]
    pub completion_tokens_details: Option<Value>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ModelList {
    #[serde(default)]
    pub data: Vec<Model>,
    #[serde(default)]
    pub object: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Model {
    pub id: String,
    #[serde(default)]
    pub created: Option<i64>,
    #[serde(default)]
    pub object: Option<String>,
    #[serde(default)]
    pub owned_by: Option<String>,
}

impl CompletionUsage {
    pub fn reasoning_tokens(&self) -> Option<u64> {
        self.completion_tokens_details
            .as_ref()
            .and_then(|details| details.get("reasoning_tokens"))
            .and_then(Value::as_u64)
    }

    pub fn cached_tokens(&self) -> Option<u64> {
        self.extra
            .get("prompt_cache_hit_tokens")
            .and_then(Value::as_u64)
            .or_else(|| {
                self.prompt_tokens_details
                    .as_ref()
                    .and_then(|details| details.get("cached_tokens"))
                    .and_then(Value::as_u64)
            })
    }

    /// DeepSeek reports uncached prompt tokens separately from cache hits.
    pub fn cache_miss_tokens(&self) -> Option<u64> {
        self.extra
            .get("prompt_cache_miss_tokens")
            .and_then(Value::as_u64)
    }

    /// OpenRouter reports request cost in its usage extension. The raw JSON
    /// number is returned so callers can preserve its provider precision.
    pub fn cost(&self) -> Option<&Value> {
        self.extra.get("cost")
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CompletionChunk {
    pub id: String,
    #[serde(default)]
    pub object: Option<String>,
    #[serde(default)]
    pub created: Option<u64>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub choices: Vec<CompletionChunkChoice>,
    #[serde(default)]
    pub usage: Option<CompletionUsage>,
    #[serde(default)]
    pub system_fingerprint: Option<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl CompletionChunk {
    pub fn is_terminal(&self) -> bool {
        self.choices
            .iter()
            .any(|choice| choice.finish_reason.is_some())
            || (self.choices.is_empty() && self.usage.is_some())
    }

    pub fn text_delta(&self) -> String {
        self.choices
            .iter()
            .filter_map(|choice| choice.delta.as_ref())
            .filter_map(|delta| delta.content.as_deref())
            .collect::<Vec<_>>()
            .join("")
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CompletionChunkChoice {
    pub index: u64,
    #[serde(default)]
    pub delta: Option<CompletionDelta>,
    #[serde(default)]
    pub finish_reason: Option<String>,
    #[serde(default)]
    pub logprobs: Option<Value>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CompletionDelta {
    #[serde(default)]
    pub role: Option<String>,
    #[serde(default)]
    pub content: Option<String>,
    #[serde(default)]
    pub tool_calls: Option<Vec<CompletionToolCallDelta>>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

/// One streamed fragment of a tool call. Only a call's first fragment names
/// its id, type and function; later ones carry its `index` and more argument
/// text.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CompletionToolCallDelta {
    #[serde(default)]
    pub index: Option<u64>,
    #[serde(default)]
    pub id: Option<String>,
    #[serde(rename = "type", default)]
    pub r#type: Option<String>,
    #[serde(default)]
    pub function: Option<CompletionFunctionCall>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

pub enum GenerationResponse {
    Complete(Box<ApiResponse<Completion>>),
    Streaming {
        stream: Box<CompletionStream>,
        accumulator: CompletionAccumulator,
    },
}

pub struct CompletionStream {
    inner: SseByteStream,
}

impl CompletionStream {
    fn new(inner: ByteStream) -> Self {
        Self {
            inner: SseByteStream::new(inner, "OpenAI completions"),
        }
    }

    pub async fn next_chunk(
        &mut self,
    ) -> Result<Option<ApiStreamEvent<CompletionChunk>>, LlmApiError> {
        while let Some(event) = self.inner.next().await? {
            if let Some(parsed) = parse_sse_event(event)? {
                return Ok(Some(parsed));
            }
        }
        Ok(None)
    }
}

/// Fields of a streamed object that name it rather than carry content: kept
/// from the first chunk that sends them instead of being concatenated.
const IDENTITY_FIELDS: &[&str] = &["id", "type", "index", "role", "name", "format"];

/// Assembles the native completion a non-streamed request would have
/// returned, as raw JSON, from the chunks of one stream.
///
/// Chat Completions has no terminal response object. The stream is complete
/// when it ends cleanly after every choice sent a `finish_reason`; a stream
/// that ends earlier is a retryable [`StreamError`], the same disposition as a
/// dropped non-streamed request. A chunk carrying an `error` fails the stream.
#[derive(Debug)]
pub struct CompletionAccumulator {
    status: u16,
    headers: HeaderSnapshot,
    completion: serde_json::Map<String, Value>,
    choices: BTreeMap<u64, serde_json::Map<String, Value>>,
}

impl CompletionAccumulator {
    pub fn new(status: u16, headers: HeaderSnapshot) -> Self {
        Self {
            status,
            headers,
            completion: serde_json::Map::new(),
            choices: BTreeMap::new(),
        }
    }

    /// Fold one chunk.
    pub fn push(&mut self, chunk: &ApiStreamEvent<CompletionChunk>) -> Result<(), LlmApiError> {
        let Some(Value::Object(raw)) = &chunk.raw_json else {
            return Ok(());
        };
        if let Some(error) = raw.get("error").filter(|error| !error.is_null()) {
            return Err(stream_chunk_error(error).into());
        }
        for (key, value) in raw {
            match key.as_str() {
                "choices" => {
                    for choice in value.as_array().into_iter().flatten() {
                        self.push_choice(choice);
                    }
                }
                "object" => {}
                _ if value.is_null() => {}
                _ => {
                    self.completion.insert(key.clone(), value.clone());
                }
            }
        }
        Ok(())
    }

    fn push_choice(&mut self, choice: &Value) {
        let Some(choice) = choice.as_object() else {
            return;
        };
        let index = choice.get("index").and_then(Value::as_u64).unwrap_or(0);
        let target = self.choices.entry(index).or_insert_with(|| {
            let mut target = serde_json::Map::new();
            target.insert("index".to_owned(), Value::from(index));
            target.insert(
                "message".to_owned(),
                serde_json::json!({ "role": "assistant", "content": null }),
            );
            target
        });
        for (key, value) in choice {
            match (key.as_str(), value) {
                ("index", _) | (_, Value::Null) => {}
                ("delta", Value::Object(delta)) => {
                    if let Some(Value::Object(message)) = target.get_mut("message") {
                        merge_delta(message, delta);
                    }
                }
                ("logprobs", Value::Object(logprobs)) => match target.get_mut("logprobs") {
                    Some(Value::Object(existing)) => merge_delta(existing, logprobs),
                    _ => {
                        target.insert(key.clone(), value.clone());
                    }
                },
                _ => {
                    target.insert(key.clone(), value.clone());
                }
            }
        }
    }

    /// The assembled completion once the stream ended cleanly.
    pub fn finish(mut self) -> Result<ApiResponse<Completion>, LlmApiError> {
        if self.choices.is_empty()
            || self
                .choices
                .values()
                .any(|choice| choice.get("finish_reason").is_none_or(Value::is_null))
        {
            return Err(StreamError::new(
                "OpenAI completions stream ended before every choice finished",
                true,
            )
            .into());
        }
        let choices = std::mem::take(&mut self.choices)
            .into_values()
            .map(|mut choice| {
                if let Some(Value::Array(calls)) = choice
                    .get_mut("message")
                    .and_then(|message| message.get_mut("tool_calls"))
                {
                    // `index` only orders streamed fragments; a complete
                    // message's tool calls do not carry it. Every streamed
                    // call is a function call, and a complete one says so
                    // even when no fragment did.
                    for call in calls.iter_mut().filter_map(Value::as_object_mut) {
                        call.remove("index");
                        call.entry("type")
                            .or_insert_with(|| Value::from("function"));
                    }
                }
                Value::Object(choice)
            })
            .collect();
        self.completion
            .insert("object".to_owned(), Value::from("chat.completion"));
        self.completion
            .insert("choices".to_owned(), Value::Array(choices));
        let raw_json = Value::Object(self.completion);
        let parsed = serde_json::from_value(raw_json.clone()).map_err(|err| {
            DecodeError::with_raw(
                format!("OpenAI streamed completion did not match expected shape: {err}"),
                raw_json.to_string(),
            )
        })?;
        Ok(ApiResponse {
            parsed,
            raw_json,
            status: self.status,
            headers: self.headers,
        })
    }
}

/// Merge a streamed delta object into what has arrived so far. Strings
/// append, nested objects merge, and array elements that carry an `index`
/// merge into the element with the same index (tool calls, OpenRouter's
/// `reasoning_details`) while other elements append (annotations). Fields in
/// [`IDENTITY_FIELDS`] keep their first value.
fn merge_delta(
    target: &mut serde_json::Map<String, Value>,
    delta: &serde_json::Map<String, Value>,
) {
    for (key, value) in delta {
        if value.is_null() {
            continue;
        }
        let Some(existing) = target.get_mut(key).filter(|existing| !existing.is_null()) else {
            target.insert(key.clone(), value.clone());
            continue;
        };
        if IDENTITY_FIELDS.contains(&key.as_str()) {
            continue;
        }
        match (existing, value) {
            (Value::String(existing), Value::String(fragment)) => {
                existing.push_str(fragment);
            }
            (Value::Object(existing), Value::Object(fragment)) => {
                merge_delta(existing, fragment);
            }
            (Value::Array(existing), Value::Array(items)) => {
                for item in items {
                    let slot =
                        item.get("index")
                            .filter(|index| !index.is_null())
                            .and_then(|index| {
                                existing
                                    .iter_mut()
                                    .find(|candidate| candidate.get("index") == Some(index))
                            });
                    match (slot, item) {
                        (Some(Value::Object(slot)), Value::Object(item)) => merge_delta(slot, item),
                        _ => existing.push(item.clone()),
                    }
                }
            }
            (existing, _) => *existing = value.clone(),
        }
    }
}

/// A chunk-level `error`, as OpenRouter sends after the response started.
/// Its code names the HTTP status the failure would have had, or the error
/// itself, so a rate limit or server failure stays retryable as it would be
/// before streaming.
fn stream_chunk_error(error: &Value) -> StreamError {
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("OpenAI completions stream failed without a message");
    let retryable = ["code", "type"]
        .iter()
        .filter_map(|field| error.get(*field))
        .any(super::is_transient_error_code);
    StreamError::new(message, retryable)
}

pub fn parse_sse_event(
    sse: SseEvent,
) -> Result<Option<ApiStreamEvent<CompletionChunk>>, LlmApiError> {
    if sse.data.trim() == "[DONE]" {
        return Ok(None);
    }
    let raw_json: Value = serde_json::from_str(&sse.data).map_err(|err| {
        DecodeError::with_raw(
            format!("invalid OpenAI completions stream chunk JSON: {err}"),
            sse.data.clone(),
        )
    })?;
    // An error chunk need not have a chunk's shape; it fails the stream with
    // its own disposition.
    if let Some(error) = raw_json.get("error").filter(|error| !error.is_null()) {
        return Err(stream_chunk_error(error).into());
    }
    let parsed: CompletionChunk = serde_json::from_value(raw_json.clone()).map_err(|err| {
        DecodeError::with_raw(
            format!("OpenAI completions stream chunk has unexpected shape: {err}"),
            raw_json.to_string(),
        )
    })?;
    Ok(Some(ApiStreamEvent::new(parsed, sse, Some(raw_json))))
}

fn bearer_auth_value(value: &str) -> Result<HeaderValue, LlmApiError> {
    HeaderValue::from_str(&format!("Bearer {value}")).map_err(|err| {
        ConfigurationError::new(format!("invalid OpenAI authorization header: {err}")).into()
    })
}

fn parse_json_response<T: serde::de::DeserializeOwned>(
    status: reqwest::StatusCode,
    headers: HeaderSnapshot,
    body: String,
    label: &str,
) -> Result<ApiResponse<T>, LlmApiError> {
    if !status.is_success() {
        return Err(parse_provider_http_error(status, headers, body).into());
    }
    let raw_json: Value = serde_json::from_str(&body).map_err(|err| {
        DecodeError::with_raw(format!("invalid {label} JSON: {err}"), body.clone())
    })?;
    let parsed = serde_json::from_value(raw_json.clone()).map_err(|err| {
        DecodeError::with_raw(
            format!("{label} did not match expected shape: {err}"),
            raw_json.to_string(),
        )
    })?;
    Ok(ApiResponse::new(parsed, raw_json, status, headers))
}

fn parse_provider_http_error(
    status: reqwest::StatusCode,
    headers: HeaderSnapshot,
    body: String,
) -> ProviderHttpError {
    let raw_json = serde_json::from_str::<Value>(&body).ok();
    let error = raw_json.as_ref().and_then(|value| value.get("error"));
    let error_code = error
        .and_then(|value| value.get("code"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let error_type = error
        .and_then(|value| value.get("type"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let message = error
        .and_then(|value| value.get("message"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| body.clone());

    ProviderHttpError::new(API_KIND, status, message.clone(), headers).with_provider_details(
        error_code,
        error_type,
        Some(message),
        raw_json,
        Some(body),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn accumulate(frames: &[Value]) -> Result<ApiResponse<Completion>, LlmApiError> {
        let mut accumulator = CompletionAccumulator::new(200, HeaderSnapshot::default());
        for frame in frames {
            let chunk = parse_sse_event(SseEvent {
                data: frame.to_string(),
                ..SseEvent::default()
            })?
            .expect("chunk");
            accumulator.push(&chunk)?;
        }
        accumulator.finish()
    }

    #[test]
    fn stream_assembles_the_completion_a_non_streamed_request_returns() {
        let chunk = |choices: Value| {
            serde_json::json!({"id": "c1", "object": "chat.completion.chunk", "created": 7,
                "model": "m", "choices": choices})
        };
        let completion = accumulate(&[
            chunk(
                serde_json::json!([{"index": 0, "delta": {"role": "assistant", "content": "",
                "reasoning_content": "Thi"}}]),
            ),
            chunk(
                serde_json::json!([{"index": 0, "delta": {"reasoning_content": "nk",
                "reasoning_details": [{"type": "reasoning.text", "index": 0, "text": "a"}]}}]),
            ),
            chunk(serde_json::json!([{"index": 0, "delta": {"content": "Hé",
                "reasoning_details": [{"type": "reasoning.text", "index": 0, "text": "b",
                    "signature": "sig"}]}}])),
            chunk(
                serde_json::json!([{"index": 0, "delta": {"content": "llo", "tool_calls": [
                    {"index": 0, "id": "call_1", "type": "function",
                        "function": {"name": "lookup", "arguments": "{\"q\":"}}
                ]}}]),
            ),
            chunk(serde_json::json!([{"index": 0, "delta": {"tool_calls": [
                {"index": 0, "function": {"arguments": "1}"}}
            ]}, "finish_reason": "tool_calls"}])),
            serde_json::json!({"id": "c1", "object": "chat.completion.chunk", "choices": [],
                "usage": {"prompt_tokens": 3, "completion_tokens": 5, "total_tokens": 8}}),
        ])
        .unwrap();
        assert_eq!(
            completion.raw_json,
            serde_json::json!({
                "id": "c1", "object": "chat.completion", "created": 7, "model": "m",
                "choices": [{"index": 0, "finish_reason": "tool_calls", "message": {
                    "role": "assistant", "content": "Héllo", "reasoning_content": "Think",
                    "reasoning_details": [
                        {"type": "reasoning.text", "index": 0, "text": "ab", "signature": "sig"}
                    ],
                    "tool_calls": [{"id": "call_1", "type": "function",
                        "function": {"name": "lookup", "arguments": "{\"q\":1}"}}]
                }}],
                "usage": {"prompt_tokens": 3, "completion_tokens": 5, "total_tokens": 8}
            })
        );
        let call = completion.parsed.tool_calls().next().expect("tool call");
        assert_eq!((call.name, call.arguments), ("lookup", "{\"q\":1}"));
    }

    #[test]
    fn a_stream_that_ends_before_its_finish_reason_is_retryable() {
        let error = accumulate(&[serde_json::json!({"id": "c1", "choices": [
            {"index": 0, "delta": {"content": "partial"}}
        ]})])
        .unwrap_err();
        assert!(error.retryable());
    }

    #[test]
    fn chunk_errors_keep_the_disposition_of_their_status_code() {
        let failed = |code: Value| {
            accumulate(&[
                serde_json::json!({"id": "c1", "error": {"code": code, "message": "x"},
                "choices": [{"index": 0, "delta": {}, "finish_reason": "error"}]}),
            ])
            .unwrap_err()
        };
        assert!(failed(serde_json::json!(502)).retryable());
        assert!(!failed(serde_json::json!(400)).retryable());
        // OpenRouter names a provider disconnect with a string code.
        assert!(failed(serde_json::json!("server_error")).retryable());
        assert!(!failed(serde_json::json!("invalid_request_error")).retryable());
    }

    #[test]
    fn an_error_chunk_without_a_chunk_shape_keeps_its_disposition() {
        let failed = |frame: Value| accumulate(&[frame]).unwrap_err();
        let error = failed(serde_json::json!({"error": {"code": 503, "message": "busy"}}));
        assert!(matches!(&error, LlmApiError::Stream(stream) if stream.message == "busy"));
        assert!(error.retryable());
        assert!(!failed(serde_json::json!({"error": {"code": 400, "message": "bad"}})).retryable());
    }

    #[test]
    fn a_streamed_tool_call_is_a_function_call_even_when_no_fragment_says_so() {
        let completion = accumulate(&[
            serde_json::json!({"id": "c1", "choices": [{"index": 0, "delta": {"tool_calls": [
                {"index": 0, "id": "call_1", "function": {"name": "lookup", "arguments": "{}"}}
            ]}, "finish_reason": "tool_calls"}]}),
        ])
        .unwrap();
        assert_eq!(
            completion.raw_json["choices"][0]["message"]["tool_calls"][0]["type"],
            "function"
        );
        let call = completion.parsed.tool_calls().next().expect("tool call");
        assert_eq!((call.name, call.arguments), ("lookup", "{}"));
    }
    use crate::RequestAuth;
    use serde_json::json;

    #[test]
    fn auth_header_prefers_per_request_auth_and_supports_bearer_tokens() {
        let client = Client::new(Config::new("deployment-key")).expect("client");

        let api_key = client
            .auth_header(Some(RequestAuth::ApiKey("universe-key")), None)
            .expect("api-key auth");
        let bearer = client
            .auth_header(Some(RequestAuth::Bearer("oauth-token")), None)
            .expect("bearer auth");
        let default = client.auth_header(None, None).expect("default auth");

        assert_eq!(api_key.to_str().expect("header"), "Bearer universe-key");
        assert_eq!(bearer.to_str().expect("header"), "Bearer oauth-token");
        assert_eq!(default.to_str().expect("header"), "Bearer deployment-key");
    }

    #[test]
    fn auth_header_fails_before_io_when_no_key_is_available() {
        let client = Client::new(Config::without_api_key()).expect("client");

        let error = client
            .auth_header(None, None)
            .expect_err("missing auth must fail");

        assert!(matches!(error, LlmApiError::Configuration(_)));
    }

    #[test]
    fn fast_service_tier_round_trips_through_request_and_response() {
        let request = CreateCompletionRequest {
            model: "gpt-5.6-sol".to_owned(),
            messages: vec![CompletionMessage::user("hello")],
            service_tier: Some("fast".to_owned()),
            ..CreateCompletionRequest::default()
        };
        let value = serde_json::to_value(request).expect("request JSON");
        assert_eq!(value["service_tier"], "fast");

        let completion: Completion = serde_json::from_value(json!({
            "id": "chatcmpl_fast",
            "service_tier": "priority",
            "choices": []
        }))
        .expect("completion");
        assert_eq!(completion.service_tier.as_deref(), Some("priority"));
    }

    #[test]
    fn completion_helpers_extract_text_usage_and_tool_calls() {
        let completion: Completion = serde_json::from_value(json!({
            "id": "chatcmpl_1",
            "object": "chat.completion",
            "choices": [{
                "index": 0,
                "finish_reason": "tool_calls",
                "message": {
                    "role": "assistant",
                    "content": "hello",
                    "tool_calls": [{
                        "id": "call_1",
                        "type": "function",
                        "function": {
                            "name": "get_weather",
                            "arguments": "{\"city\":\"Zurich\"}"
                        }
                    }]
                }
            }],
            "usage": {
                "prompt_tokens": 3,
                "completion_tokens": 4,
                "total_tokens": 7,
                "completion_tokens_details": { "reasoning_tokens": 1 }
            }
        }))
        .expect("completion");

        assert_eq!(completion.output_text(), "hello");
        assert_eq!(
            completion
                .usage
                .as_ref()
                .and_then(CompletionUsage::reasoning_tokens),
            Some(1)
        );
        let calls = completion.tool_calls().collect::<Vec<_>>();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "get_weather");
    }

    #[test]
    fn compatible_extensions_preserve_reasoning_annotations_cache_and_cost() {
        let completion: Completion = serde_json::from_value(json!({
            "id": "chatcmpl_extensions",
            "choices": [{
                "index": 0,
                "finish_reason": "tool_calls",
                "message": {
                    "role": "assistant",
                    "content": null,
                    "reasoning_content": "private chain",
                    "reasoning": "provider reasoning",
                    "reasoning_details": [{"type":"reasoning.text","text":"exact"}],
                    "annotations": [{"type":"url_citation","url_citation":{"url":"https://example.com"}}]
                }
            }],
            "usage": {
                "prompt_tokens": 11,
                "completion_tokens": 5,
                "total_tokens": 16,
                "prompt_cache_hit_tokens": 7,
                "prompt_cache_miss_tokens": 4,
                "cost": 0.0000123
            }
        }))
        .expect("completion");

        let message = completion.choices[0].message.as_ref().expect("message");
        assert_eq!(
            message.reasoning_state(),
            BTreeMap::from([
                ("reasoning".to_owned(), json!("provider reasoning")),
                ("reasoning_content".to_owned(), json!("private chain")),
                (
                    "reasoning_details".to_owned(),
                    json!([{"type":"reasoning.text","text":"exact"}]),
                ),
            ])
        );
        assert!(message.annotations().is_some());
        let usage = completion.usage.as_ref().expect("usage");
        assert_eq!(usage.cached_tokens(), Some(7));
        assert_eq!(usage.cache_miss_tokens(), Some(4));
        assert_eq!(usage.cost(), Some(&json!(0.0000123)));
    }

    #[test]
    fn parse_sse_event_preserves_raw_json_and_text_delta() {
        let sse = SseEvent {
            event: None,
            data: r#"{"id":"chatcmpl_1","object":"chat.completion.chunk","choices":[{"index":0,"delta":{"content":"hi"},"finish_reason":null}]}"#.to_string(),
            id: None,
            retry: None,
        };

        let parsed = parse_sse_event(sse).expect("parse").expect("event");

        assert_eq!(parsed.parsed.text_delta(), "hi");
        assert_eq!(
            parsed
                .raw_json
                .as_ref()
                .and_then(|raw| raw.get("id"))
                .and_then(Value::as_str),
            Some("chatcmpl_1")
        );
    }
}
