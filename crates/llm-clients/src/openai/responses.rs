//! Native OpenAI Responses API client.
//!
//! API reference:
//! - <https://developers.openai.com/api/reference/resources/responses>

use crate::error::{ConfigurationError, DecodeError, LlmApiError, ProviderHttpError, StreamError};
use crate::transport::http::{join_url, normalize_base_url};
use crate::transport::{
    ApiResponse, ApiStreamEvent, EndpointOverride, HeaderSnapshot, HttpClient, HttpClientConfig,
};
use crate::{SseEvent, SseParser};
use bytes::Bytes;
use futures_util::{Stream, StreamExt};
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, HeaderValue};
use reqwest::{Method, Url};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, VecDeque};
use std::pin::Pin;
use std::time::Duration;

pub const API_KIND: &str = "openai:responses";
const DEFAULT_BASE_URL: &str = "https://api.openai.com/v1";
pub const DEFAULT_RESPONSES_REQUEST_TIMEOUT: Duration = Duration::from_secs(300);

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
        let http = HttpClientConfig {
            request_timeout: DEFAULT_RESPONSES_REQUEST_TIMEOUT,
            ..HttpClientConfig::default()
        };
        Self {
            api_key: None,
            base_url: DEFAULT_BASE_URL.to_string(),
            organization: None,
            project: None,
            http,
        }
    }

    pub fn from_env() -> Result<Self, LlmApiError> {
        let api_key = std::env::var("OPENAI_API_KEY").map_err(|_| {
            ConfigurationError::new("OPENAI_API_KEY must be set for openai:responses")
        })?;
        if api_key.trim().is_empty() {
            return Err(ConfigurationError::new("OPENAI_API_KEY is set but empty").into());
        }
        Ok(Self::new(api_key).with_env_overrides())
    }

    /// Like [`Config::from_env`], but tolerates a missing or empty
    /// `OPENAI_API_KEY`: requests must then carry a per-request key.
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
    responses_url: Url,
    compact_url: Url,
    input_tokens_url: Url,
    models_url: Url,
    /// Configured `Authorization` value; requests may override it with a
    /// per-request key, and fail before I/O when neither exists.
    auth: Option<HeaderValue>,
}

impl Client {
    pub fn new(config: Config) -> Result<Self, LlmApiError> {
        let base_url = normalize_base_url(&config.base_url)?;
        let responses_url = join_url(&base_url, "responses")?;
        let compact_url = join_url(&base_url, "responses/compact")?;
        let input_tokens_url = join_url(&base_url, "responses/input_tokens")?;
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
            responses_url,
            compact_url,
            input_tokens_url,
            models_url,
            auth,
        })
    }

    /// Effective `Authorization` value: the per-request auth when supplied,
    /// otherwise the configured key. OpenAI sends API keys and OAuth tokens
    /// the same way (`Bearer`). Fails before any I/O when neither exists.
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
        request: CreateResponseRequest,
    ) -> Result<ApiResponse<Response>, LlmApiError> {
        self.create_with_auth(request, None).await
    }

    /// List account-visible models directly from OpenAI's Models API.
    pub async fn list_models(&self) -> Result<ApiResponse<ModelList>, LlmApiError> {
        self.list_models_with_auth(None).await
    }

    /// Like [`Self::list_models`], with an API-key or OAuth bearer override.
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

    pub async fn create_with_auth(
        &self,
        request: CreateResponseRequest,
        auth: Option<crate::RequestAuth<'_>>,
    ) -> Result<ApiResponse<Response>, LlmApiError> {
        self.create_with_transport(request, auth, None).await
    }

    pub async fn create_with_transport(
        &self,
        request: CreateResponseRequest,
        auth: Option<crate::RequestAuth<'_>>,
        endpoint: Option<&EndpointOverride>,
    ) -> Result<ApiResponse<Response>, LlmApiError> {
        let response = self.post_response(request, auth, endpoint, false).await?;
        let status = response.status();
        let headers = HeaderSnapshot::from_headermap(response.headers());
        let body = response
            .text()
            .await
            .map_err(|err| self.http.transport_error(err))?;
        parse_json_response(status, headers, body, "OpenAI response")
    }

    async fn post_response(
        &self,
        mut request: CreateResponseRequest,
        auth: Option<crate::RequestAuth<'_>>,
        endpoint: Option<&EndpointOverride>,
        stream: bool,
    ) -> Result<reqwest::Response, LlmApiError> {
        request.stream = Some(stream);
        let auth = self.transport_auth_header(auth, endpoint)?;
        let mut request_builder = self.http.request_with_endpoint(
            Method::POST,
            self.responses_url.clone(),
            "responses",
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

    /// Some compatible endpoints return a complete JSON response to a streaming request.
    pub async fn generate_stream(
        &self,
        request: CreateResponseRequest,
        auth: Option<crate::RequestAuth<'_>>,
        endpoint: Option<&EndpointOverride>,
    ) -> Result<GenerationResponse, LlmApiError> {
        let response = self.post_response(request, auth, endpoint, true).await?;
        let status = response.status();
        let headers = HeaderSnapshot::from_headermap(response.headers());
        if !status.is_success()
            || response
                .headers()
                .get("content-type")
                .and_then(|value| value.to_str().ok())
                .is_some_and(|value| value.starts_with("application/json"))
        {
            let body = response
                .text()
                .await
                .map_err(|err| self.http.transport_error(err))?;
            return Ok(GenerationResponse::Complete(Box::new(parse_json_response(
                status,
                headers,
                body,
                "OpenAI response",
            )?)));
        }
        Ok(GenerationResponse::Streaming {
            stream: Box::new(ResponseStream::new(Box::pin(response.bytes_stream()))),
            status: status.as_u16(),
            headers,
        })
    }

    pub async fn retrieve(
        &self,
        response_id: &str,
        mut request: RetrieveResponseRequest,
    ) -> Result<ApiResponse<Response>, LlmApiError> {
        request.stream = Some(false);
        let response = self
            .http
            .request(Method::GET, self.response_url(response_id)?)
            .header(AUTHORIZATION, self.auth_header(None, None)?)
            .query(&request)
            .send()
            .await
            .map_err(|err| self.http.transport_error(err))?;

        let status = response.status();
        let headers = HeaderSnapshot::from_headermap(response.headers());
        let body = response
            .text()
            .await
            .map_err(|err| self.http.transport_error(err))?;
        parse_json_response(status, headers, body, "OpenAI retrieved response")
    }

    pub async fn retrieve_stream(
        &self,
        response_id: &str,
        mut request: RetrieveResponseRequest,
    ) -> Result<ResponseStream, LlmApiError> {
        request.stream = Some(true);
        let response = self
            .http
            .request(Method::GET, self.response_url(response_id)?)
            .header(AUTHORIZATION, self.auth_header(None, None)?)
            .query(&request)
            .send()
            .await
            .map_err(|err| self.http.transport_error(err))?;

        let status = response.status();
        let headers = HeaderSnapshot::from_headermap(response.headers());
        if !status.is_success() {
            let body = response
                .text()
                .await
                .map_err(|err| self.http.transport_error(err))?;
            return Err(parse_provider_http_error(status, headers, body).into());
        }

        Ok(ResponseStream::new(Box::pin(response.bytes_stream())))
    }

    pub async fn delete(
        &self,
        response_id: &str,
    ) -> Result<ApiResponse<DeletedResponse>, LlmApiError> {
        let response = self
            .http
            .request(Method::DELETE, self.response_url(response_id)?)
            .header(AUTHORIZATION, self.auth_header(None, None)?)
            .send()
            .await
            .map_err(|err| self.http.transport_error(err))?;

        let status = response.status();
        let headers = HeaderSnapshot::from_headermap(response.headers());
        let body = response
            .text()
            .await
            .map_err(|err| self.http.transport_error(err))?;
        parse_json_response(status, headers, body, "OpenAI deleted response")
    }

    pub async fn cancel(&self, response_id: &str) -> Result<ApiResponse<Response>, LlmApiError> {
        let response = self
            .http
            .request(
                Method::POST,
                self.response_subresource_url(response_id, "cancel")?,
            )
            .header(AUTHORIZATION, self.auth_header(None, None)?)
            .send()
            .await
            .map_err(|err| self.http.transport_error(err))?;

        let status = response.status();
        let headers = HeaderSnapshot::from_headermap(response.headers());
        let body = response
            .text()
            .await
            .map_err(|err| self.http.transport_error(err))?;
        parse_json_response(status, headers, body, "OpenAI cancelled response")
    }

    pub async fn compact(
        &self,
        request: CompactResponseRequest,
    ) -> Result<ApiResponse<CompactResponse>, LlmApiError> {
        self.compact_with_auth(request, None).await
    }

    pub async fn compact_with_auth(
        &self,
        request: CompactResponseRequest,
        auth: Option<crate::RequestAuth<'_>>,
    ) -> Result<ApiResponse<CompactResponse>, LlmApiError> {
        self.compact_with_transport(request, auth, None).await
    }

    pub async fn compact_with_transport(
        &self,
        request: CompactResponseRequest,
        auth: Option<crate::RequestAuth<'_>>,
        endpoint: Option<&EndpointOverride>,
    ) -> Result<ApiResponse<CompactResponse>, LlmApiError> {
        let auth = self.transport_auth_header(auth, endpoint)?;
        let mut request_builder = self.http.request_with_endpoint(
            Method::POST,
            self.compact_url.clone(),
            "responses/compact",
            endpoint,
        )?;
        if let Some(auth) = auth {
            request_builder = request_builder.header(AUTHORIZATION, auth);
        }
        let response = request_builder
            .json(&request)
            .send()
            .await
            .map_err(|err| self.http.transport_error(err))?;

        let status = response.status();
        let headers = HeaderSnapshot::from_headermap(response.headers());
        let body = response
            .text()
            .await
            .map_err(|err| self.http.transport_error(err))?;
        parse_json_response(status, headers, body, "OpenAI compact response")
    }

    pub async fn list_input_items(
        &self,
        response_id: &str,
        request: ListInputItemsRequest,
    ) -> Result<ApiResponse<ResponseItemList>, LlmApiError> {
        let response = self
            .http
            .request(
                Method::GET,
                self.response_subresource_url(response_id, "input_items")?,
            )
            .header(AUTHORIZATION, self.auth_header(None, None)?)
            .query(&request)
            .send()
            .await
            .map_err(|err| self.http.transport_error(err))?;

        let status = response.status();
        let headers = HeaderSnapshot::from_headermap(response.headers());
        let body = response
            .text()
            .await
            .map_err(|err| self.http.transport_error(err))?;
        parse_json_response(status, headers, body, "OpenAI response input items")
    }

    pub async fn count_input_tokens(
        &self,
        request: CountInputTokensRequest,
    ) -> Result<ApiResponse<InputTokens>, LlmApiError> {
        let response = self
            .http
            .request(Method::POST, self.input_tokens_url.clone())
            .header(AUTHORIZATION, self.auth_header(None, None)?)
            .json(&request)
            .send()
            .await
            .map_err(|err| self.http.transport_error(err))?;

        let status = response.status();
        let headers = HeaderSnapshot::from_headermap(response.headers());
        let body = response
            .text()
            .await
            .map_err(|err| self.http.transport_error(err))?;
        parse_json_response(status, headers, body, "OpenAI response input tokens")
    }

    pub async fn stream(
        &self,
        request: CreateResponseRequest,
    ) -> Result<ResponseStream, LlmApiError> {
        let response = self.post_response(request, None, None, true).await?;
        let status = response.status();
        let headers = HeaderSnapshot::from_headermap(response.headers());
        if !status.is_success() {
            let body = response
                .text()
                .await
                .map_err(|err| self.http.transport_error(err))?;
            return Err(parse_provider_http_error(status, headers, body).into());
        }

        Ok(ResponseStream::new(Box::pin(response.bytes_stream())))
    }

    fn response_url(&self, response_id: &str) -> Result<Url, LlmApiError> {
        self.response_subresource_url(response_id, "")
    }

    fn response_subresource_url(
        &self,
        response_id: &str,
        subresource: &str,
    ) -> Result<Url, LlmApiError> {
        let response_id = response_id.trim();
        if response_id.is_empty() {
            return Err(ConfigurationError::new("response_id must not be empty").into());
        }

        let mut url = self.responses_url.clone();
        {
            let mut segments = url
                .path_segments_mut()
                .map_err(|_| ConfigurationError::new("responses URL cannot be a base"))?;
            segments.push(response_id);
            if !subresource.is_empty() {
                segments.push(subresource);
            }
        }
        Ok(url)
    }
}

fn bearer_auth_value(api_key: &str) -> Result<HeaderValue, LlmApiError> {
    let mut value = HeaderValue::from_str(&format!("Bearer {api_key}"))
        .map_err(|err| ConfigurationError::new(format!("invalid OpenAI API key header: {err}")))?;
    value.set_sensitive(true);
    Ok(value)
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CreateResponseRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input: Option<ResponseInput>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instructions: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous_response_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<Tool>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<ToolChoice>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<Reasoning>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub include: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<BTreeMap<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parallel_tool_calls: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub store: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service_tier: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_management: Option<Value>,
    /// Routes requests sharing a prefix to the same cache; OpenAI's prompt
    /// cache is automatic but best-effort without it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_cache_key: Option<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl CreateResponseRequest {
    pub fn text(model: impl Into<String>, input: impl Into<String>) -> Self {
        Self {
            model: Some(model.into()),
            input: Some(ResponseInput::Text(input.into())),
            ..Self::default()
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct RetrieveResponseRequest {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub include: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub include_obfuscation: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub starting_after: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CompactResponseRequest {
    pub model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input: Option<ResponseInput>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl CompactResponseRequest {
    pub fn text(model: impl Into<String>, input: impl Into<String>) -> Self {
        Self {
            model: model.into(),
            input: Some(ResponseInput::Text(input.into())),
            extra: BTreeMap::new(),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ListInputItemsRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub after: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub include: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order: Option<ListOrder>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ListOrder {
    Asc,
    Desc,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CountInputTokensRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input: Option<ResponseInput>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instructions: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conversation: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<Tool>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<ToolChoice>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<Reasoning>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub truncation: Option<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl CountInputTokensRequest {
    pub fn text(model: impl Into<String>, input: impl Into<String>) -> Self {
        Self {
            model: Some(model.into()),
            input: Some(ResponseInput::Text(input.into())),
            ..Self::default()
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ResponseInput {
    Text(String),
    Items(Vec<ResponseInputItem>),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ResponseInputItem {
    Message(InputMessage),
    FunctionCallOutput(FunctionCallOutput),
    Raw(Value),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageRole {
    System,
    Developer,
    User,
    Assistant,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InputMessage {
    pub role: MessageRole,
    pub content: InputMessageContent,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum InputMessageContent {
    Text(String),
    Parts(Vec<InputContent>),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum InputContent {
    InputText {
        #[serde(rename = "type")]
        r#type: InputContentType,
        text: String,
    },
    InputImage {
        #[serde(rename = "type")]
        r#type: InputImageContentType,
        /// URL or `data:<mime>;base64,<data>` payload.
        image_url: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
    },
    InputFile {
        #[serde(rename = "type")]
        r#type: InputFileContentType,
        #[serde(skip_serializing_if = "Option::is_none")]
        filename: Option<String>,
        /// `data:<mime>;base64,<data>` payload (the API accepts PDF only).
        #[serde(skip_serializing_if = "Option::is_none")]
        file_data: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        file_id: Option<String>,
    },
    Raw(Value),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputContentType {
    InputText,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputImageContentType {
    InputImage,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputFileContentType {
    InputFile,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FunctionCallOutput {
    #[serde(rename = "type")]
    pub r#type: FunctionCallOutputType,
    pub call_id: String,
    pub output: String,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FunctionCallOutputType {
    FunctionCallOutput,
    CustomToolCallOutput,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Tool {
    Function(FunctionTool),
    Custom(CustomTool),
    Raw(Value),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CustomTool {
    #[serde(rename = "type")]
    pub r#type: CustomToolType,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub format: CustomToolFormat,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CustomToolType {
    Custom,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CustomToolFormat {
    Grammar { syntax: String, definition: String },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FunctionTool {
    #[serde(rename = "type")]
    pub r#type: FunctionToolType,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub parameters: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub strict: Option<bool>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl FunctionTool {
    pub fn new(name: impl Into<String>, parameters: Value) -> Self {
        Self {
            r#type: FunctionToolType::Function,
            name: name.into(),
            description: None,
            parameters,
            strict: None,
            extra: BTreeMap::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FunctionToolType {
    Function,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ToolChoice {
    Mode(ToolChoiceMode),
    Function {
        r#type: FunctionToolType,
        name: String,
    },
    Custom {
        r#type: CustomToolType,
        name: String,
    },
    Raw(Value),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolChoiceMode {
    Auto,
    Required,
    None,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Reasoning {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

/// OpenAI `GET /v1/models` response. The Models API exposes availability and
/// identity only; it intentionally carries no per-model Responses capability
/// matrix.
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

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Response {
    pub id: String,
    #[serde(default)]
    pub object: Option<String>,
    #[serde(default)]
    pub created_at: Option<f64>,
    #[serde(default)]
    pub status: Option<ResponseStatus>,
    #[serde(default)]
    pub error: Option<ResponseError>,
    #[serde(default)]
    pub incomplete_details: Option<IncompleteDetails>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub service_tier: Option<String>,
    #[serde(default)]
    pub output: Vec<ResponseOutputItem>,
    #[serde(default)]
    pub usage: Option<Usage>,
    #[serde(default)]
    pub reasoning: Option<Reasoning>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl Response {
    pub fn output_text(&self) -> String {
        self.output
            .iter()
            .flat_map(|item| item.content.iter())
            .filter_map(|part| part.text.as_deref())
            .collect::<Vec<_>>()
            .join("")
    }

    pub fn function_calls(&self) -> impl Iterator<Item = FunctionCallRef<'_>> {
        self.output
            .iter()
            .filter(|item| item.r#type == "function_call")
            .filter_map(FunctionCallRef::from_item)
    }

    pub fn reasoning_summaries(&self) -> impl Iterator<Item = &str> {
        self.output
            .iter()
            .filter(|item| item.r#type == "reasoning")
            .flat_map(|item| item.summary.iter().chain(item.content.iter()))
            .filter_map(|part| part.text.as_deref())
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CompactResponse {
    pub id: String,
    #[serde(default)]
    pub object: Option<String>,
    #[serde(default)]
    pub created_at: Option<f64>,
    #[serde(default)]
    pub output: Vec<ResponseOutputItem>,
    #[serde(default)]
    pub usage: Option<Usage>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct DeletedResponse {
    pub id: String,
    #[serde(default)]
    pub object: Option<String>,
    pub deleted: bool,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResponseStatus {
    Completed,
    Failed,
    InProgress,
    Incomplete,
    Cancelled,
    Queued,
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IncompleteDetails {
    pub reason: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResponseError {
    #[serde(default)]
    pub code: Option<String>,
    #[serde(default)]
    pub message: Option<String>,
    #[serde(default)]
    pub r#type: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ResponseOutputItem {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(rename = "type")]
    pub r#type: String,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub role: Option<String>,
    #[serde(default)]
    pub content: Vec<ResponseContent>,
    #[serde(default)]
    pub summary: Vec<ResponseContent>,
    #[serde(default)]
    pub call_id: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub arguments: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ResponseItemList {
    #[serde(default)]
    pub object: Option<String>,
    #[serde(default)]
    pub data: Vec<ResponseOutputItem>,
    #[serde(default)]
    pub first_id: Option<String>,
    #[serde(default)]
    pub last_id: Option<String>,
    #[serde(default)]
    pub has_more: bool,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ResponseContent {
    #[serde(rename = "type")]
    pub r#type: String,
    #[serde(default)]
    pub text: Option<String>,
    /// Model-authored refusal text (`{"type": "refusal"}` parts).
    #[serde(default)]
    pub refusal: Option<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FunctionCallRef<'a> {
    pub item_id: Option<&'a str>,
    pub call_id: Option<&'a str>,
    pub name: &'a str,
    pub arguments: &'a str,
}

impl<'a> FunctionCallRef<'a> {
    fn from_item(item: &'a ResponseOutputItem) -> Option<Self> {
        Some(Self {
            item_id: item.id.as_deref(),
            call_id: item.call_id.as_deref(),
            name: item.name.as_deref()?,
            arguments: item.arguments.as_deref().unwrap_or(""),
        })
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Usage {
    #[serde(default)]
    pub input_tokens: Option<u64>,
    #[serde(default)]
    pub output_tokens: Option<u64>,
    #[serde(default)]
    pub total_tokens: Option<u64>,
    #[serde(default)]
    pub input_tokens_details: Option<Value>,
    #[serde(default)]
    pub output_tokens_details: Option<Value>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputTokens {
    #[serde(default)]
    pub object: Option<String>,
    pub input_tokens: u64,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl Usage {
    pub fn reasoning_tokens(&self) -> Option<u64> {
        self.output_tokens_details
            .as_ref()
            .and_then(|details| details.get("reasoning_tokens"))
            .and_then(Value::as_u64)
    }

    pub fn cached_tokens(&self) -> Option<u64> {
        self.input_tokens_details
            .as_ref()
            .and_then(|details| details.get("cached_tokens"))
            .and_then(Value::as_u64)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct StreamEvent {
    #[serde(rename = "type")]
    #[serde(default)]
    pub r#type: String,
    #[serde(default)]
    pub sequence_number: Option<u64>,
    #[serde(default)]
    pub response: Option<Response>,
    #[serde(default)]
    pub item: Option<ResponseOutputItem>,
    #[serde(default)]
    pub item_id: Option<String>,
    #[serde(default)]
    pub output_index: Option<u64>,
    #[serde(default)]
    pub content_index: Option<u64>,
    #[serde(default)]
    pub delta: Option<String>,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub arguments: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub error: Option<ResponseError>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl StreamEvent {
    pub fn is_terminal(&self) -> bool {
        matches!(
            self.r#type.as_str(),
            "response.completed"
                | "response.failed"
                | "response.incomplete"
                | "response.cancelled"
                | "error"
        )
    }
}

type ByteStream = Pin<Box<dyn Stream<Item = Result<Bytes, reqwest::Error>> + Send>>;

pub enum GenerationResponse {
    Complete(Box<ApiResponse<Response>>),
    Streaming {
        stream: Box<ResponseStream>,
        status: u16,
        headers: HeaderSnapshot,
    },
}

pub struct ResponseStream {
    utf8_tail: Vec<u8>,
    inner: ByteStream,
    parser: SseParser,
    pending: VecDeque<ApiStreamEvent<StreamEvent>>,
    done: bool,
}

impl ResponseStream {
    fn new(inner: ByteStream) -> Self {
        Self {
            inner,
            utf8_tail: Vec::new(),
            parser: SseParser::new(),
            pending: VecDeque::new(),
            done: false,
        }
    }

    pub async fn next_event(&mut self) -> Result<Option<ApiStreamEvent<StreamEvent>>, LlmApiError> {
        loop {
            if let Some(event) = self.pending.pop_front() {
                return Ok(Some(event));
            }
            if self.done {
                return Ok(None);
            }

            match self.inner.next().await {
                Some(Ok(bytes)) => {
                    self.utf8_tail.extend_from_slice(&bytes);
                    let valid = match std::str::from_utf8(&self.utf8_tail) {
                        Ok(text) => text.len(),
                        Err(error) if error.error_len().is_none() => error.valid_up_to(),
                        Err(error) => {
                            return Err(StreamError::new(
                                format!("invalid UTF-8 in Responses stream: {error}"),
                                false,
                            )
                            .into());
                        }
                    };
                    let events = self.parser.push(
                        std::str::from_utf8(&self.utf8_tail[..valid]).expect("validated prefix"),
                    );
                    self.utf8_tail.drain(..valid);
                    for event in events {
                        if let Some(parsed) = parse_sse_event(event)? {
                            self.pending.push_back(parsed);
                        }
                    }
                }
                Some(Err(err)) => {
                    return Err(StreamError::new(
                        format!("OpenAI stream read failed: {err}"),
                        true,
                    )
                    .into());
                }
                None => {
                    if !self.utf8_tail.is_empty() {
                        return Err(StreamError::new(
                            "Responses stream ended during a UTF-8 character",
                            true,
                        )
                        .into());
                    }
                    self.done = true;
                    if let Some(event) = std::mem::take(&mut self.parser).finish()
                        && let Some(parsed) = parse_sse_event(event)?
                    {
                        self.pending.push_back(parsed);
                    }
                }
            }
        }
    }
}

pub fn parse_sse_event(sse: SseEvent) -> Result<Option<ApiStreamEvent<StreamEvent>>, LlmApiError> {
    if sse.data.trim() == "[DONE]" {
        return Ok(None);
    }
    let raw_json: Value = serde_json::from_str(&sse.data).map_err(|err| {
        DecodeError::with_raw(
            format!("invalid OpenAI Responses stream event JSON: {err}"),
            sse.data.clone(),
        )
    })?;
    let mut parsed: StreamEvent = serde_json::from_value(raw_json.clone()).map_err(|err| {
        DecodeError::with_raw(
            format!("OpenAI Responses stream event has unexpected shape: {err}"),
            raw_json.to_string(),
        )
    })?;
    if parsed.r#type.is_empty()
        && let Some(event_name) = &sse.event
    {
        parsed.r#type = event_name.clone();
    }
    Ok(Some(ApiStreamEvent::new(parsed, sse, Some(raw_json))))
}

fn parse_json_response<T: DeserializeOwned>(
    status: reqwest::StatusCode,
    headers: HeaderSnapshot,
    body: String,
    context: &str,
) -> Result<ApiResponse<T>, LlmApiError> {
    if !status.is_success() {
        return Err(parse_provider_http_error(status, headers, body).into());
    }

    let raw_json: Value = serde_json::from_str(&body)
        .map_err(|err| DecodeError::with_raw(format!("invalid OpenAI JSON: {err}"), body))?;
    let parsed: T = serde_json::from_value(raw_json.clone()).map_err(|err| {
        DecodeError::with_raw(
            format!("{context} did not match expected shape: {err}"),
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
    use serde_json::json;

    #[tokio::test(flavor = "current_thread")]
    async fn stream_accepts_utf8_split_across_transport_chunks() {
        let frame = "data: {\"type\":\"response.output_text.delta\",\"delta\":\"字🌱\"}\n\n";
        let chunks = frame
            .as_bytes()
            .iter()
            .map(|byte| Ok(Bytes::from(vec![*byte])))
            .collect::<Vec<_>>();
        let mut stream = ResponseStream::new(Box::pin(futures_util::stream::iter(chunks)));
        let event = stream.next_event().await.unwrap().unwrap();
        assert_eq!(event.parsed.delta.as_deref(), Some("字🌱"));
        assert!(stream.next_event().await.unwrap().is_none());
    }

    #[test]
    fn config_new_uses_extended_responses_timeout() {
        let config = Config::new("test-key");

        assert_eq!(
            config.http.request_timeout,
            DEFAULT_RESPONSES_REQUEST_TIMEOUT
        );
        assert_eq!(
            config.http.connect_timeout,
            HttpClientConfig::default().connect_timeout
        );
    }

    #[test]
    fn fast_service_tier_round_trips_through_request_and_response() {
        let request = CreateResponseRequest {
            model: Some("gpt-5.6-sol".to_owned()),
            input: Some(ResponseInput::Text("hello".to_owned())),
            service_tier: Some("fast".to_owned()),
            ..CreateResponseRequest::default()
        };
        let value = serde_json::to_value(request).expect("request JSON");
        assert_eq!(value["service_tier"], "fast");

        let response: Response = serde_json::from_value(json!({
            "id": "resp_fast",
            "service_tier": "priority",
            "output": []
        }))
        .expect("response");
        assert_eq!(response.service_tier.as_deref(), Some("priority"));
    }

    #[test]
    fn response_helpers_extract_output_text_usage_and_function_calls() {
        let response: Response = serde_json::from_value(json!({
            "id": "resp_1",
            "object": "response",
            "status": "completed",
            "output": [
                {
                    "id": "msg_1",
                    "type": "message",
                    "role": "assistant",
                    "content": [{ "type": "output_text", "text": "Hello" }]
                },
                {
                    "id": "fc_1",
                    "type": "function_call",
                    "call_id": "call_1",
                    "name": "get_weather",
                    "arguments": "{\"city\":\"Zurich\"}"
                }
            ],
            "usage": {
                "input_tokens": 3,
                "output_tokens": 4,
                "total_tokens": 7,
                "output_tokens_details": { "reasoning_tokens": 2 }
            }
        }))
        .expect("response");

        assert_eq!(response.output_text(), "Hello");
        assert_eq!(
            response.usage.as_ref().and_then(Usage::reasoning_tokens),
            Some(2)
        );
        let calls = response.function_calls().collect::<Vec<_>>();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "get_weather");
        assert_eq!(calls[0].call_id, Some("call_1"));
    }

    #[test]
    fn model_list_keeps_the_identity_fields_returned_by_openai() {
        let models: ModelList = serde_json::from_value(json!({
            "object": "list",
            "data": [{
                "id": "gpt-test",
                "object": "model",
                "created": 1,
                "owned_by": "openai"
            }]
        }))
        .expect("model list");

        assert_eq!(models.data[0].id, "gpt-test");
        assert_eq!(models.data[0].created, Some(1));
        assert_eq!(models.data[0].owned_by.as_deref(), Some("openai"));
    }

    #[test]
    fn parse_sse_event_uses_raw_json_and_event_type() {
        let sse = SseEvent {
            event: Some("response.output_text.delta".to_string()),
            data: r#"{"type":"response.output_text.delta","delta":"hi","sequence_number":1}"#
                .to_string(),
            id: None,
            retry: None,
        };

        let parsed = parse_sse_event(sse).expect("parse").expect("event");

        assert_eq!(parsed.parsed.r#type, "response.output_text.delta");
        assert_eq!(parsed.parsed.delta.as_deref(), Some("hi"));
        assert_eq!(
            parsed
                .raw_json
                .as_ref()
                .and_then(|raw| raw.get("delta"))
                .and_then(Value::as_str),
            Some("hi")
        );
    }
}
