//! Native Anthropic Messages API client.
//!
//! API reference:
//! - <https://platform.claude.com/docs/en/api/messages/create>
//! - <https://platform.claude.com/docs/en/api/messages/count_tokens>
//! - <https://platform.claude.com/docs/en/build-with-claude/streaming>

use crate::SseEvent;
use crate::error::{ConfigurationError, DecodeError, LlmApiError, ProviderHttpError, StreamError};
use crate::transport::http::{join_url, normalize_base_url};
use crate::transport::sse::{ByteStream, SseByteStream, is_complete_json};
use crate::transport::{ApiResponse, ApiStreamEvent, HeaderSnapshot, HttpClient, HttpClientConfig};
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderValue};
use reqwest::{Method, Url};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

const CONTEXT_LENGTH_EXCEEDED_CODE: &str = "context_length_exceeded";
pub const API_KIND: &str = "anthropic:messages";
pub const DEFAULT_ANTHROPIC_VERSION: &str = "2023-06-01";
/// Beta header required when authenticating with an OAuth bearer token
/// instead of an API key.
pub const ANTHROPIC_OAUTH_BETA: &str = "oauth-2025-04-20";
/// Current beta header for Anthropic's provider-hosted MCP connector.
pub const ANTHROPIC_MCP_BETA: &str = "mcp-client-2025-11-20";
/// Beta header for `thinking.block_binding`, which chooses what the API does
/// with preserved thinking whose conversation prefix has changed. The field
/// is rejected without it, so requests carrying it always send the header.
pub const ANTHROPIC_THINKING_BINDING_BETA: &str = "thinking-binding-controls-2026-08-01";
pub const ANTHROPIC_COMPACTION_BETA: &str = "compact-2026-01-12";
pub const ANTHROPIC_ON_DEMAND_COMPACTION_BETA: &str = "compact-2026-09-04";
const DEFAULT_BASE_URL: &str = "https://api.anthropic.com/v1";

#[derive(Clone, Debug, PartialEq)]
pub struct Config {
    /// Default API key for every request. `None` builds a client that can
    /// only send requests carrying a per-request key.
    pub api_key: Option<String>,
    pub base_url: String,
    pub anthropic_version: String,
    pub beta_headers: Vec<String>,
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
            anthropic_version: DEFAULT_ANTHROPIC_VERSION.to_string(),
            beta_headers: Vec::new(),
            http: HttpClientConfig::default(),
        }
    }

    /// A keyless config with the process transport overrides applied
    /// (`ANTHROPIC_BASE_URL`, `ANTHROPIC_VERSION`, `ANTHROPIC_BETA`). It
    /// never reads an API key: every request must carry its own.
    pub fn from_env_transport() -> Self {
        Self::without_api_key().with_env_overrides()
    }

    fn with_env_overrides(mut self) -> Self {
        if let Ok(base_url) = std::env::var("ANTHROPIC_BASE_URL") {
            self.base_url = base_url;
        }
        if let Ok(version) = std::env::var("ANTHROPIC_VERSION") {
            self.anthropic_version = version;
        }
        if let Ok(beta_headers) = std::env::var("ANTHROPIC_BETA") {
            self.beta_headers = split_beta_headers(&beta_headers);
        }
        self
    }
}

#[derive(Clone, Debug)]
pub struct Client {
    http: HttpClient,
    base_url: Url,
    messages_url: Url,
    count_tokens_url: Url,
    models_url: Url,
    /// Configured `x-api-key` value; requests may override it with
    /// per-request auth, and fail before I/O when neither exists.
    auth: Option<HeaderValue>,
    /// Configured beta headers, kept so OAuth bearer requests can merge the
    /// OAuth beta into them instead of replacing the default header.
    beta_headers: Vec<String>,
}

impl Client {
    pub fn new(config: Config) -> Result<Self, LlmApiError> {
        let base_url = normalize_base_url(&config.base_url)?;
        let messages_url = join_url(&base_url, "messages")?;
        let count_tokens_url = join_url(&base_url, "messages/count_tokens")?;
        let models_url = join_url(&base_url, "models")?;
        let auth = config
            .api_key
            .as_deref()
            .map(api_key_header_value)
            .transpose()?;
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        headers.insert(
            "anthropic-version",
            HeaderValue::from_str(&config.anthropic_version).map_err(|err| {
                ConfigurationError::new(format!("invalid anthropic-version header: {err}"))
            })?,
        );
        if !config.beta_headers.is_empty() {
            headers.insert(
                "anthropic-beta",
                HeaderValue::from_str(&config.beta_headers.join(",")).map_err(|err| {
                    ConfigurationError::new(format!("invalid anthropic-beta header: {err}"))
                })?,
            );
        }

        Ok(Self {
            base_url,
            http: HttpClient::with_headers(config.http, headers)?,
            messages_url,
            count_tokens_url,
            models_url,
            auth,
            beta_headers: config.beta_headers,
        })
    }

    /// Effective `x-api-key` value: the per-request key when supplied,
    /// otherwise the configured key. Fails before any I/O when neither exists.
    fn auth_header(&self, api_key: Option<&str>) -> Result<HeaderValue, LlmApiError> {
        match api_key {
            Some(api_key) => api_key_header_value(api_key),
            None => self.auth.clone().ok_or_else(|| {
                ConfigurationError::new(
                    "no Anthropic API key configured for this client and no per-request auth provided",
                )
                .into()
            }),
        }
    }

    /// The `anthropic-beta` value for a request needing `request_betas`
    /// beyond the configured ones, or `None` when the configured default
    /// header already covers it. A per-request header replaces the default,
    /// so the merge re-includes the configured betas.
    fn request_beta_header(
        &self,
        request_betas: &[&str],
    ) -> Result<Option<HeaderValue>, LlmApiError> {
        let mut betas = self.beta_headers.clone();
        for beta in request_betas {
            if !betas.iter().any(|existing| existing == beta) {
                betas.push((*beta).to_owned());
            }
        }
        if betas.len() == self.beta_headers.len() {
            return Ok(None);
        }
        HeaderValue::from_str(&betas.join(","))
            .map(Some)
            .map_err(|err| {
                ConfigurationError::new(format!("invalid anthropic-beta header: {err}")).into()
            })
    }

    /// Attach per-request auth and betas: API keys go in `x-api-key`; OAuth
    /// bearer tokens go in `Authorization` and add the OAuth beta.
    fn apply_auth(
        &self,
        builder: reqwest::RequestBuilder,
        auth: Option<crate::RequestAuth<'_>>,
        request_betas: &[&str],
    ) -> Result<reqwest::RequestBuilder, LlmApiError> {
        let with_betas = |builder: reqwest::RequestBuilder, oauth: bool| {
            let mut betas = request_betas.to_vec();
            if oauth {
                betas.push(ANTHROPIC_OAUTH_BETA);
            }
            Ok::<_, LlmApiError>(match self.request_beta_header(&betas)? {
                Some(header) => builder.header("anthropic-beta", header),
                None => builder,
            })
        };
        let token = match auth {
            Some(crate::RequestAuth::None) => {
                return Err(ConfigurationError::new(
                    "anonymous Anthropic requests are not supported",
                )
                .into());
            }
            None | Some(crate::RequestAuth::ApiKey(_)) => {
                let api_key = match auth {
                    Some(crate::RequestAuth::ApiKey(api_key)) => Some(api_key),
                    _ => None,
                };
                return with_betas(
                    builder.header("x-api-key", self.auth_header(api_key)?),
                    false,
                );
            }
            Some(crate::RequestAuth::Bearer(token)) => token,
            Some(crate::RequestAuth::ScopedBearer(bearer)) => bearer.token_for(&self.base_url)?,
        };
        let mut bearer = HeaderValue::from_str(&format!("Bearer {token}")).map_err(|err| {
            ConfigurationError::new(format!("invalid Anthropic bearer token header: {err}"))
        })?;
        bearer.set_sensitive(true);
        with_betas(builder.header(AUTHORIZATION, bearer), true)
    }

    pub async fn create(
        &self,
        request: CreateMessageRequest,
    ) -> Result<ApiResponse<Message>, LlmApiError> {
        self.create_with_auth(request, None).await
    }

    /// List every account-visible Anthropic model. Anthropic paginates this
    /// endpoint, so pagination is consumed here rather than exposed through
    /// Lightspeed's `models/list` API.
    pub async fn list_models(&self) -> Result<Vec<ModelInfo>, LlmApiError> {
        self.list_models_with_auth(None).await
    }

    /// Like [`Self::list_models`], with an API-key or OAuth bearer override.
    pub async fn list_models_with_auth(
        &self,
        auth: Option<crate::RequestAuth<'_>>,
    ) -> Result<Vec<ModelInfo>, LlmApiError> {
        let mut after_id = None;
        let mut models = Vec::new();
        loop {
            let page = self
                .list_models_page_with_auth(after_id.as_deref(), auth)
                .await?;
            models.extend(page.data);
            if !page.has_more {
                return Ok(models);
            }
            after_id = page.last_id;
            if after_id.is_none() {
                return Err(
                    DecodeError::new("Anthropic model list has_more=true without last_id").into(),
                );
            }
        }
    }

    async fn list_models_page_with_auth(
        &self,
        after_id: Option<&str>,
        auth: Option<crate::RequestAuth<'_>>,
    ) -> Result<ModelListPage, LlmApiError> {
        let mut url = self.models_url.clone();
        {
            let mut query = url.query_pairs_mut();
            query.append_pair("limit", "1000");
            if let Some(after_id) = after_id {
                query.append_pair("after_id", after_id);
            }
        }
        let builder = self.http.request(Method::GET, url);
        let response = self
            .apply_auth(builder, auth, &[])?
            .send()
            .await
            .map_err(|err| self.http.transport_error(err))?;
        let status = response.status();
        let headers = HeaderSnapshot::from_headermap(response.headers());
        let body = response
            .text()
            .await
            .map_err(|err| self.http.transport_error(err))?;
        Ok(parse_json_response(status, headers, body, "Anthropic model list")?.parsed)
    }

    pub async fn create_with_auth(
        &self,
        request: CreateMessageRequest,
        auth: Option<crate::RequestAuth<'_>>,
    ) -> Result<ApiResponse<Message>, LlmApiError> {
        let response = self.post_message(request, auth, false).await?;
        let status = response.status();
        let headers = HeaderSnapshot::from_headermap(response.headers());
        let body = response
            .text()
            .await
            .map_err(|err| self.http.transport_error(err))?;
        parse_json_response(status, headers, body, "Anthropic message")
    }

    async fn post_message(
        &self,
        mut request: CreateMessageRequest,
        auth: Option<crate::RequestAuth<'_>>,
        stream: bool,
    ) -> Result<reqwest::Response, LlmApiError> {
        request.stream = Some(stream);
        let builder = self.http.request(Method::POST, self.messages_url.clone());
        self.apply_auth(builder, auth, &request.required_betas())?
            .json(&request)
            .send()
            .await
            .map_err(|err| self.http.transport_error(err))
    }

    /// Stream one message. An error status, or a compatible endpoint that
    /// answers with a complete JSON message, comes back as
    /// [`GenerationResponse::Complete`]; fold a stream with
    /// [`MessageAccumulator`].
    pub async fn generate_stream(
        &self,
        request: CreateMessageRequest,
        auth: Option<crate::RequestAuth<'_>>,
    ) -> Result<GenerationResponse, LlmApiError> {
        let response = self.post_message(request, auth, true).await?;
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
                "Anthropic message",
            )?)));
        }
        Ok(GenerationResponse::Streaming {
            stream: Box::new(MessageStream::new(Box::pin(response.bytes_stream()))),
            accumulator: MessageAccumulator::new(status.as_u16(), headers),
        })
    }

    pub async fn stream(
        &self,
        request: CreateMessageRequest,
    ) -> Result<MessageStream, LlmApiError> {
        let response = self.post_message(request, None, true).await?;
        let status = response.status();
        let headers = HeaderSnapshot::from_headermap(response.headers());
        if !status.is_success() {
            let body = response
                .text()
                .await
                .map_err(|err| self.http.transport_error(err))?;
            return Err(parse_provider_http_error(status, headers, body).into());
        }

        Ok(MessageStream::new(Box::pin(response.bytes_stream())))
    }

    pub async fn count_tokens(
        &self,
        request: CountTokensRequest,
    ) -> Result<ApiResponse<CountTokensResponse>, LlmApiError> {
        let response = self
            .http
            .request(Method::POST, self.count_tokens_url.clone())
            .header("x-api-key", self.auth_header(None)?)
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
        parse_json_response(status, headers, body, "Anthropic count tokens response")
    }
}

fn api_key_header_value(api_key: &str) -> Result<HeaderValue, LlmApiError> {
    let mut value = HeaderValue::from_str(api_key).map_err(|err| {
        ConfigurationError::new(format!("invalid Anthropic API key header: {err}"))
    })?;
    value.set_sensitive(true);
    Ok(value)
}

/// Anthropic `GET /v1/models` page.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ModelListPage {
    #[serde(default)]
    pub data: Vec<ModelInfo>,
    #[serde(default)]
    pub first_id: Option<String>,
    #[serde(default)]
    pub has_more: bool,
    #[serde(default)]
    pub last_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ModelInfo {
    pub id: String,
    #[serde(default)]
    pub capabilities: Option<ModelCapabilities>,
    #[serde(default)]
    pub created_at: Option<String>,
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub max_input_tokens: Option<u64>,
    #[serde(default)]
    pub max_tokens: Option<u64>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ModelCapabilities {
    #[serde(default)]
    pub effort: Option<EffortCapability>,
    /// Whether the model reads image content blocks.
    #[serde(default)]
    pub image_input: Option<CapabilitySupport>,
    /// Whether the model reads PDF document blocks.
    #[serde(default)]
    pub pdf_input: Option<CapabilitySupport>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct EffortCapability {
    #[serde(default)]
    pub low: Option<CapabilitySupport>,
    #[serde(default)]
    pub medium: Option<CapabilitySupport>,
    #[serde(default)]
    pub high: Option<CapabilitySupport>,
    #[serde(default)]
    pub max: Option<CapabilitySupport>,
    #[serde(default)]
    pub xhigh: Option<CapabilitySupport>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilitySupport {
    #[serde(default)]
    pub supported: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CreateMessageRequest {
    pub model: String,
    pub max_tokens: u64,
    pub messages: Vec<MessageParam>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system: Option<SystemContent>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_sequences: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking: Option<Thinking>,
    /// Output/effort configuration used with adaptive thinking models
    /// (e.g. `{"effort": "high"}`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_config: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<ToolChoice>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<Tool>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top_k: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service_tier: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub container: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mcp_servers: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_management: Option<Value>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl CreateMessageRequest {
    /// Betas the request body depends on, sent alongside the configured ones.
    pub fn required_betas(&self) -> Vec<&'static str> {
        let mut betas = Vec::new();
        let compaction_enabled = self.context_management.as_ref().is_some_and(|management| {
            management["edits"]
                .as_array()
                .is_some_and(|edits| edits.iter().any(|edit| edit["type"] == "compact_20260112"))
        });
        let replays_compaction = self.messages.iter().any(|message| {
            matches!(&message.content, MessageParamContent::Blocks(blocks) if blocks.iter().any(|block| {
                matches!(block, ContentBlockParam::Raw(raw) if raw["type"] == "compaction")
            }))
        });
        let signed_compaction = self.messages.iter().any(|message| {
            matches!(&message.content, MessageParamContent::Blocks(blocks) if blocks.iter().any(|block| {
                matches!(block, ContentBlockParam::Raw(raw) if raw["type"] == "compaction" && raw.get("signature").is_some_and(|s| s.is_string()))
            }))
        });
        if self.extra.contains_key("compaction") || (signed_compaction && !compaction_enabled) {
            betas.push(ANTHROPIC_ON_DEMAND_COMPACTION_BETA);
        } else if compaction_enabled || replays_compaction {
            betas.push(ANTHROPIC_COMPACTION_BETA);
        }
        if self
            .thinking
            .as_ref()
            .is_some_and(|thinking| thinking.extra.contains_key("block_binding"))
        {
            betas.push(ANTHROPIC_THINKING_BINDING_BETA);
        }
        betas
    }

    pub fn user_text(model: impl Into<String>, text: impl Into<String>, max_tokens: u64) -> Self {
        Self {
            model: model.into(),
            max_tokens,
            messages: vec![MessageParam::user(text)],
            system: None,
            metadata: None,
            stop_sequences: None,
            stream: None,
            temperature: None,
            thinking: None,
            output_config: None,
            tool_choice: None,
            tools: None,
            top_k: None,
            top_p: None,
            service_tier: None,
            container: None,
            mcp_servers: None,
            context_management: None,
            extra: BTreeMap::new(),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CountTokensRequest {
    pub model: String,
    pub messages: Vec<MessageParam>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system: Option<SystemContent>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking: Option<Thinking>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<ToolChoice>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<Tool>>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl CountTokensRequest {
    pub fn user_text(model: impl Into<String>, text: impl Into<String>) -> Self {
        Self {
            model: model.into(),
            messages: vec![MessageParam::user(text)],
            ..Self::default()
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SystemContent {
    Text(String),
    Blocks(Vec<ContentBlockParam>),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MessageParam {
    pub role: MessageRole,
    pub content: MessageParamContent,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl MessageParam {
    pub fn user(text: impl Into<String>) -> Self {
        Self {
            role: MessageRole::User,
            content: MessageParamContent::Text(text.into()),
            extra: BTreeMap::new(),
        }
    }

    pub fn assistant(blocks: Vec<ContentBlockParam>) -> Self {
        Self {
            role: MessageRole::Assistant,
            content: MessageParamContent::Blocks(blocks),
            extra: BTreeMap::new(),
        }
    }

    pub fn user_blocks(blocks: Vec<ContentBlockParam>) -> Self {
        Self {
            role: MessageRole::User,
            content: MessageParamContent::Blocks(blocks),
            extra: BTreeMap::new(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageRole {
    User,
    Assistant,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum MessageParamContent {
    Text(String),
    Blocks(Vec<ContentBlockParam>),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ContentBlockParam {
    Text(TextBlockParam),
    Image(ImageBlockParam),
    Document(DocumentBlockParam),
    ToolUse(ToolUseBlockParam),
    ToolResult(ToolResultBlockParam),
    Thinking(ThinkingBlockParam),
    RedactedThinking(RedactedThinkingBlockParam),
    Raw(Value),
}

impl ContentBlockParam {
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text(TextBlockParam {
            r#type: "text".to_string(),
            text: text.into(),
            cache_control: None,
            extra: BTreeMap::new(),
        })
    }

    pub fn image_base64(media_type: impl Into<String>, data: impl Into<String>) -> Self {
        Self::Image(ImageBlockParam {
            r#type: "image".to_string(),
            source: ImageSourceParam {
                r#type: "base64".to_string(),
                media_type: media_type.into(),
                data: data.into(),
            },
            cache_control: None,
            extra: BTreeMap::new(),
        })
    }

    /// A base64 document block (PDF).
    pub fn document_base64(
        media_type: impl Into<String>,
        data: impl Into<String>,
        title: Option<String>,
    ) -> Self {
        Self::Document(DocumentBlockParam {
            r#type: "document".to_string(),
            source: DocumentSourceParam {
                r#type: "base64".to_string(),
                media_type: media_type.into(),
                data: data.into(),
            },
            title,
            cache_control: None,
            extra: BTreeMap::new(),
        })
    }

    /// A plain-text document block; the API requires `text/plain` for text
    /// sources, so markdown/CSV content is carried as plain text.
    pub fn document_text(data: impl Into<String>, title: Option<String>) -> Self {
        Self::Document(DocumentBlockParam {
            r#type: "document".to_string(),
            source: DocumentSourceParam {
                r#type: "text".to_string(),
                media_type: "text/plain".to_string(),
                data: data.into(),
            },
            title,
            cache_control: None,
            extra: BTreeMap::new(),
        })
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DocumentBlockParam {
    #[serde(rename = "type")]
    pub r#type: String,
    pub source: DocumentSourceParam,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_control: Option<Value>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DocumentSourceParam {
    #[serde(rename = "type")]
    pub r#type: String,
    pub media_type: String,
    pub data: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ImageBlockParam {
    #[serde(rename = "type")]
    pub r#type: String,
    pub source: ImageSourceParam,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_control: Option<Value>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ImageSourceParam {
    #[serde(rename = "type")]
    pub r#type: String,
    pub media_type: String,
    pub data: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TextBlockParam {
    #[serde(rename = "type")]
    pub r#type: String,
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_control: Option<Value>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolUseBlockParam {
    #[serde(rename = "type")]
    pub r#type: String,
    pub id: String,
    pub name: String,
    pub input: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_control: Option<Value>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolResultBlockParam {
    #[serde(rename = "type")]
    pub r#type: String,
    pub tool_use_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_error: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_control: Option<Value>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ThinkingBlockParam {
    #[serde(rename = "type")]
    pub r#type: String,
    pub thinking: String,
    pub signature: String,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RedactedThinkingBlockParam {
    #[serde(rename = "type")]
    pub r#type: String,
    pub data: String,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Tool {
    Custom(ToolDefinition),
    Raw(Value),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolDefinition {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub input_schema: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_control: Option<Value>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl ToolDefinition {
    pub fn new(name: impl Into<String>, input_schema: Value) -> Self {
        Self {
            name: name.into(),
            description: None,
            input_schema,
            cache_control: None,
            extra: BTreeMap::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolChoice {
    #[serde(rename = "type")]
    pub r#type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disable_parallel_tool_use: Option<bool>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl ToolChoice {
    pub fn auto() -> Self {
        Self::mode("auto")
    }

    pub fn any() -> Self {
        Self::mode("any")
    }

    pub fn none() -> Self {
        Self::mode("none")
    }

    pub fn tool(name: impl Into<String>) -> Self {
        Self {
            r#type: "tool".to_string(),
            name: Some(name.into()),
            disable_parallel_tool_use: None,
            extra: BTreeMap::new(),
        }
    }

    fn mode(r#type: impl Into<String>) -> Self {
        Self {
            r#type: r#type.into(),
            name: None,
            disable_parallel_tool_use: None,
            extra: BTreeMap::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Thinking {
    #[serde(rename = "type")]
    pub r#type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub budget_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display: Option<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl Thinking {
    pub fn enabled(budget_tokens: u64) -> Self {
        Self {
            r#type: "enabled".to_string(),
            budget_tokens: Some(budget_tokens),
            display: None,
            extra: BTreeMap::new(),
        }
    }

    /// Adaptive thinking for models that control thinking through
    /// `output_config.effort` instead of a token budget.
    pub fn adaptive() -> Self {
        Self {
            r#type: "adaptive".to_string(),
            budget_tokens: None,
            display: None,
            extra: BTreeMap::new(),
        }
    }

    /// Set the thinking display mode (`"summarized"` or `"omitted"`); current
    /// models omit the summary text unless asked for it.
    pub fn with_display(mut self, display: impl Into<String>) -> Self {
        self.display = Some(display.into());
        self
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub id: String,
    #[serde(default)]
    pub r#type: Option<String>,
    #[serde(default)]
    pub role: Option<String>,
    #[serde(default)]
    pub content: Vec<ContentBlock>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub stop_reason: Option<StopReason>,
    #[serde(default)]
    pub stop_sequence: Option<String>,
    /// Populated only for `stop_reason: refusal`.
    #[serde(default)]
    pub stop_details: Option<StopDetails>,
    #[serde(default)]
    pub usage: Option<Usage>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

/// Structured detail for a `refusal` stop: the classifier category (an open
/// set such as `cyber` or `reasoning_extraction`) and an explanation.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct StopDetails {
    #[serde(rename = "type", default)]
    pub r#type: Option<String>,
    #[serde(default)]
    pub category: Option<String>,
    #[serde(default)]
    pub explanation: Option<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl Message {
    pub fn output_text(&self) -> String {
        self.content
            .iter()
            .filter(|block| block.r#type == "text")
            .filter_map(|block| block.text.as_deref())
            .collect::<Vec<_>>()
            .join("")
    }

    pub fn tool_uses(&self) -> impl Iterator<Item = ToolUseRef<'_>> {
        self.content
            .iter()
            .filter(|block| block.r#type == "tool_use")
            .filter_map(ToolUseRef::from_block)
    }

    pub fn thinking_blocks(&self) -> impl Iterator<Item = &ContentBlock> {
        self.content
            .iter()
            .filter(|block| block.r#type == "thinking" || block.r#type == "redacted_thinking")
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ContentBlock {
    #[serde(rename = "type")]
    pub r#type: String,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub thinking: Option<String>,
    #[serde(default)]
    pub signature: Option<String>,
    #[serde(default)]
    pub data: Option<String>,
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub input: Option<Value>,
    #[serde(default)]
    pub tool_use_id: Option<String>,
    #[serde(default)]
    pub content: Option<Value>,
    #[serde(default)]
    pub is_error: Option<bool>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ToolUseRef<'a> {
    pub id: &'a str,
    pub name: &'a str,
    pub input: Option<&'a Value>,
}

impl<'a> ToolUseRef<'a> {
    fn from_block(block: &'a ContentBlock) -> Option<Self> {
        Some(Self {
            id: block.id.as_deref()?,
            name: block.name.as_deref()?,
            input: block.input.as_ref(),
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    EndTurn,
    MaxTokens,
    StopSequence,
    ToolUse,
    PauseTurn,
    Refusal,
    #[serde(alias = "model_context_window_exceeded")]
    ModelContextWindow,
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Usage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub iterations: Option<Vec<Usage>>,
    #[serde(default)]
    pub input_tokens: Option<u64>,
    #[serde(default)]
    pub output_tokens: Option<u64>,
    #[serde(default)]
    pub cache_creation_input_tokens: Option<u64>,
    #[serde(default)]
    pub cache_read_input_tokens: Option<u64>,
    #[serde(default)]
    pub server_tool_use: Option<Value>,
    #[serde(default)]
    pub service_tier: Option<String>,
    #[serde(default)]
    pub output_tokens_details: Option<OutputTokensDetails>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl Usage {
    pub fn total_tokens(&self) -> Option<u64> {
        Some(self.input_tokens? + self.output_tokens?)
    }

    /// Billed thinking tokens from `output_tokens_details`; a subset of
    /// `output_tokens` that is reported even when the summary text is
    /// omitted from the response.
    pub fn thinking_tokens(&self) -> Option<u64> {
        self.output_tokens_details
            .as_ref()
            .and_then(|details| details.thinking_tokens)
    }
}

/// Read-only breakdown of `output_tokens`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct OutputTokensDetails {
    #[serde(default)]
    pub thinking_tokens: Option<u64>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CountTokensResponse {
    #[serde(default)]
    pub input_tokens: Option<u64>,
    #[serde(default)]
    pub cache_creation_input_tokens: Option<u64>,
    #[serde(default)]
    pub cache_read_input_tokens: Option<u64>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct StreamEvent {
    #[serde(rename = "type")]
    #[serde(default)]
    pub r#type: String,
    #[serde(default)]
    pub index: Option<u64>,
    #[serde(default)]
    pub message: Option<Message>,
    #[serde(default)]
    pub content_block: Option<ContentBlock>,
    #[serde(default)]
    pub delta: Option<StreamDelta>,
    #[serde(default)]
    pub usage: Option<Usage>,
    #[serde(default)]
    pub error: Option<AnthropicError>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl StreamEvent {
    pub fn is_terminal(&self) -> bool {
        matches!(self.r#type.as_str(), "message_stop" | "error")
    }

    pub fn text_delta(&self) -> Option<&str> {
        self.delta
            .as_ref()
            .filter(|delta| delta.r#type == "text_delta")
            .and_then(|delta| delta.text.as_deref())
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct StreamDelta {
    #[serde(rename = "type")]
    #[serde(default)]
    pub r#type: String,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub thinking: Option<String>,
    #[serde(default)]
    pub signature: Option<String>,
    #[serde(default)]
    pub partial_json: Option<String>,
    #[serde(default)]
    pub stop_reason: Option<StopReason>,
    #[serde(default)]
    pub stop_sequence: Option<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnthropicError {
    #[serde(default)]
    pub r#type: Option<String>,
    #[serde(default)]
    pub message: Option<String>,
}

pub enum GenerationResponse {
    Complete(Box<ApiResponse<Message>>),
    Streaming {
        stream: Box<MessageStream>,
        accumulator: MessageAccumulator,
    },
}

pub struct MessageStream {
    inner: SseByteStream,
}

impl MessageStream {
    fn new(inner: ByteStream) -> Self {
        Self {
            inner: SseByteStream::new(inner, "Anthropic"),
        }
    }

    pub async fn next_event(&mut self) -> Result<Option<ApiStreamEvent<StreamEvent>>, LlmApiError> {
        match self.inner.next().await? {
            Some(event) => parse_sse_event(event).map(Some),
            None => Ok(None),
        }
    }
}

/// Mid-stream `error` event types that the same request may retry, as it
/// would the equivalent HTTP status on a non-streamed request.
const RETRYABLE_STREAM_ERRORS: &[&str] = &["overloaded_error", "api_error", "rate_limit_error"];

/// Assembles the native message a non-streamed request would have returned,
/// as raw JSON, from the events of one stream.
///
/// The stream is complete only at `message_stop`; a stream that ends before
/// it is a retryable [`StreamError`], the same disposition as a dropped
/// non-streamed request.
#[derive(Debug)]
pub struct MessageAccumulator {
    status: u16,
    headers: HeaderSnapshot,
    message: serde_json::Map<String, Value>,
    /// `input_json_delta` fragments per content index, parsed at block stop.
    partial_json: BTreeMap<u64, String>,
}

impl MessageAccumulator {
    pub fn new(status: u16, headers: HeaderSnapshot) -> Self {
        Self {
            status,
            headers,
            message: serde_json::Map::new(),
            partial_json: BTreeMap::new(),
        }
    }

    /// Fold one event. Returns the complete message at `message_stop`.
    pub fn push(
        &mut self,
        event: &ApiStreamEvent<StreamEvent>,
    ) -> Result<Option<ApiResponse<Message>>, LlmApiError> {
        let Some(Value::Object(raw)) = &event.raw_json else {
            return Ok(None);
        };
        match event.parsed.r#type.as_str() {
            "message_start" => {
                if let Some(Value::Object(message)) = raw.get("message") {
                    self.message = message.clone();
                }
            }
            "content_block_start" => {
                let index = Self::index(event)?;
                let block = raw.get("content_block").cloned().unwrap_or(Value::Null);
                let content = self.content()?;
                if content.len() <= index {
                    content.resize(index + 1, Value::Null);
                }
                content[index] = block;
            }
            "content_block_delta" => {
                let index = Self::index(event)?;
                let Some(Value::Object(delta)) = raw.get("delta") else {
                    return Ok(None);
                };
                if delta.get("type").and_then(Value::as_str) == Some("input_json_delta") {
                    if let Some(fragment) = delta.get("partial_json").and_then(Value::as_str) {
                        self.partial_json
                            .entry(index as u64)
                            .or_default()
                            .push_str(fragment);
                    }
                    return Ok(None);
                }
                let block = self.block(index)?;
                apply_block_delta(block, delta);
            }
            "content_block_stop" => {
                let index = Self::index(event)?;
                if let Some(json) = self.partial_json.remove(&(index as u64)) {
                    let input = if json.trim().is_empty() {
                        Value::Object(serde_json::Map::new())
                    } else {
                        serde_json::from_str(&json).map_err(|err| {
                            DecodeError::with_raw(
                                format!("Anthropic streamed tool input is not JSON: {err}"),
                                json.clone(),
                            )
                        })?
                    };
                    self.block(index)?.insert("input".to_owned(), input);
                }
            }
            "message_delta" => {
                for (key, value) in raw {
                    match key.as_str() {
                        "type" => {}
                        "delta" => {
                            if let Value::Object(delta) = value {
                                for (key, value) in delta {
                                    self.message.insert(key.clone(), value.clone());
                                }
                            }
                        }
                        "usage" => {
                            let usage = self
                                .message
                                .entry("usage")
                                .or_insert_with(|| Value::Object(serde_json::Map::new()));
                            match (usage, value) {
                                (Value::Object(usage), Value::Object(update)) => {
                                    for (key, value) in update {
                                        usage.insert(key.clone(), value.clone());
                                    }
                                }
                                (usage, value) => *usage = value.clone(),
                            }
                        }
                        _ => {
                            self.message.insert(key.clone(), value.clone());
                        }
                    }
                }
            }
            "message_stop" => return self.finish().map(Some),
            "error" => {
                let error = event.parsed.error.clone().unwrap_or_default();
                let retryable = error
                    .r#type
                    .as_deref()
                    .is_some_and(|kind| RETRYABLE_STREAM_ERRORS.contains(&kind));
                let message = error
                    .message
                    .unwrap_or_else(|| "Anthropic stream failed without a message".to_owned());
                let kind = error.r#type.unwrap_or_else(|| "error".to_owned());
                return Err(StreamError::new(format!("{kind}: {message}"), retryable).into());
            }
            _ => {}
        }
        Ok(None)
    }

    fn index(event: &ApiStreamEvent<StreamEvent>) -> Result<usize, LlmApiError> {
        event
            .parsed
            .index
            .and_then(|index| usize::try_from(index).ok())
            .ok_or_else(|| {
                DecodeError::new(format!(
                    "Anthropic {} event has no content index",
                    event.parsed.r#type
                ))
                .into()
            })
    }

    fn content(&mut self) -> Result<&mut Vec<Value>, LlmApiError> {
        match self
            .message
            .entry("content")
            .or_insert_with(|| Value::Array(Vec::new()))
        {
            Value::Array(content) => Ok(content),
            _ => Err(DecodeError::new("Anthropic streamed message content is not an array").into()),
        }
    }

    fn block(&mut self, index: usize) -> Result<&mut serde_json::Map<String, Value>, LlmApiError> {
        match self.content()?.get_mut(index) {
            Some(Value::Object(block)) => Ok(block),
            _ => Err(DecodeError::new(format!(
                "Anthropic stream updated content block {index} before it started"
            ))
            .into()),
        }
    }

    fn finish(&mut self) -> Result<ApiResponse<Message>, LlmApiError> {
        if !self.partial_json.is_empty() {
            return Err(DecodeError::new("Anthropic stream stopped inside a tool input").into());
        }
        let raw_json = Value::Object(std::mem::take(&mut self.message));
        let parsed = serde_json::from_value(raw_json.clone()).map_err(|err| {
            DecodeError::with_raw(
                format!("Anthropic streamed message did not match expected shape: {err}"),
                raw_json.to_string(),
            )
        })?;
        Ok(ApiResponse {
            parsed,
            raw_json,
            status: self.status,
            headers: std::mem::take(&mut self.headers),
        })
    }
}

/// Apply one `content_block_delta` to its block. Text-like fields append and
/// citations accumulate; any other field of a delta type this client does not
/// name is appended when it is a string and replaced otherwise, so new block
/// kinds still assemble into the shape a non-streamed response carries.
fn apply_block_delta(
    block: &mut serde_json::Map<String, Value>,
    delta: &serde_json::Map<String, Value>,
) {
    for (key, value) in delta {
        match (key.as_str(), value) {
            ("type", _) => {}
            ("citation", citation) => {
                match block
                    .entry("citations")
                    .or_insert_with(|| Value::Array(Vec::new()))
                {
                    Value::Array(citations) => citations.push(citation.clone()),
                    other => *other = Value::Array(vec![citation.clone()]),
                }
            }
            (_, Value::String(fragment)) => match block.get_mut(key) {
                Some(Value::String(existing)) => existing.push_str(fragment),
                _ => {
                    block.insert(key.clone(), value.clone());
                }
            },
            _ => {
                block.insert(key.clone(), value.clone());
            }
        }
    }
}

pub fn parse_sse_event(sse: SseEvent) -> Result<ApiStreamEvent<StreamEvent>, LlmApiError> {
    let raw_json: Value = serde_json::from_str(&sse.data).map_err(|err| {
        DecodeError::with_raw(
            format!("invalid Anthropic stream event JSON: {err}"),
            sse.data.clone(),
        )
    })?;
    let mut parsed: StreamEvent = serde_json::from_value(raw_json.clone()).map_err(|err| {
        DecodeError::with_raw(
            format!("Anthropic stream event has unexpected shape: {err}"),
            raw_json.to_string(),
        )
    })?;
    if parsed.r#type.is_empty()
        && let Some(event_name) = &sse.event
    {
        parsed.r#type = event_name.clone();
    }
    Ok(ApiStreamEvent::new(parsed, sse, Some(raw_json)))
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
        .map_err(|err| DecodeError::with_raw(format!("invalid Anthropic JSON: {err}"), body))?;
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
        overflow_error_code(error_type.as_deref(), &message),
        error_type,
        Some(message),
        raw_json,
        Some(body),
    )
}

/// Anthropic's overflow rejection carries no code of its own and none of the
/// wording shared across providers, so it is named here, where the error type
/// is known, and not by widening the shared hints with a phrase as loose as
/// "too long". The second phrase is what models before 4.5 answer when input
/// plus `max_tokens` is over the window.
fn overflow_error_code(error_type: Option<&str>, message: &str) -> Option<String> {
    let message = message.to_ascii_lowercase();
    (error_type == Some("invalid_request_error")
        && (message.contains("prompt is too long") || message.contains("exceed context limit")))
    .then(|| CONTEXT_LENGTH_EXCEEDED_CODE.to_owned())
}

fn split_beta_headers(value: &str) -> Vec<String> {
    value
        .split([',', ' '])
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(str::to_string)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ProviderFailureKind;
    use serde_json::json;

    fn http_error(
        status: reqwest::StatusCode,
        error_type: &str,
        message: &str,
    ) -> ProviderHttpError {
        let body = json!({
            "type": "error",
            "error": { "type": error_type, "message": message },
            "request_id": "req_test",
        });
        parse_provider_http_error(status, HeaderSnapshot::default(), body.to_string())
    }

    #[test]
    fn transport_config_never_carries_a_key() {
        assert_eq!(Config::from_env_transport().api_key, None);
    }

    #[test]
    fn model_info_reads_image_and_pdf_input() {
        let info: ModelInfo = serde_json::from_value(json!({
            "id": "claude-sonnet-5",
            "type": "model",
            "display_name": "Claude Sonnet 5",
            "created_at": "2026-02-17T00:00:00Z",
            "max_input_tokens": 1_000_000,
            "max_tokens": 128_000,
            "capabilities": {
                "image_input": { "supported": true },
                "pdf_input": { "supported": false },
                "effort": { "high": { "supported": true } },
                "citations": { "supported": true }
            }
        }))
        .expect("model info");
        let capabilities = info.capabilities.expect("capabilities");

        assert_eq!(
            capabilities.image_input,
            Some(CapabilitySupport { supported: true })
        );
        assert_eq!(
            capabilities.pdf_input,
            Some(CapabilitySupport { supported: false })
        );

        let bare: ModelInfo =
            serde_json::from_value(json!({ "id": "claude", "capabilities": {} })).expect("bare");
        let bare = bare.capabilities.expect("capabilities");
        assert_eq!(bare.image_input, None);
        assert_eq!(bare.pdf_input, None);
    }

    #[test]
    fn overflow_rejections_classify_as_context_length() {
        for message in [
            "prompt is too long: 250000 tokens > 200000 maximum",
            "input length and `max_tokens` exceed context limit: 180000 + 40000 > 200000, \
             decrease input length or `max_tokens` and try again",
        ] {
            let error = http_error(
                reqwest::StatusCode::BAD_REQUEST,
                "invalid_request_error",
                message,
            );
            assert_eq!(error.kind, ProviderFailureKind::ContextLength, "{message}");
            assert_eq!(error.message, message);
            let error = LlmApiError::from(error);
            assert!(!error.retryable());
            assert!(error.request_rejection().is_some());
        }
    }

    #[test]
    fn the_overflow_code_needs_the_error_type_and_the_wording() {
        let other_rejection = http_error(
            reqwest::StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "messages.0: tool name is too long",
        );
        assert_eq!(other_rejection.kind, ProviderFailureKind::InvalidRequest);
        assert_eq!(other_rejection.error_code, None);

        let not_a_rejection = http_error(
            reqwest::StatusCode::INTERNAL_SERVER_ERROR,
            "api_error",
            "prompt is too long",
        );
        assert_eq!(not_a_rejection.kind, ProviderFailureKind::Server);
    }

    fn client_with_betas(betas: &[&str]) -> Client {
        let mut config = Config::new("test-key");
        config.beta_headers = betas.iter().map(|beta| (*beta).to_owned()).collect();
        Client::new(config).expect("client")
    }

    #[test]
    fn compaction_betas_merge_with_thinking_and_configured_betas() {
        let mut request = CreateMessageRequest::user_text("model", "hi", 16);
        request.context_management = Some(json!({"edits": [{"type": "compact_20260112"}]}));
        let mut thinking = Thinking::adaptive();
        thinking.extra.insert(
            "block_binding".to_owned(),
            json!({"prefix_mismatch_behavior": "drop_block"}),
        );
        request.thinking = Some(thinking);
        assert_eq!(
            request.required_betas(),
            [ANTHROPIC_COMPACTION_BETA, ANTHROPIC_THINKING_BINDING_BETA]
        );
        let client = client_with_betas(&["context-1m", ANTHROPIC_COMPACTION_BETA]);
        let mut betas = request.required_betas();
        betas.push(ANTHROPIC_OAUTH_BETA);
        assert_eq!(
            client
                .request_beta_header(&betas)
                .unwrap()
                .unwrap()
                .to_str()
                .unwrap(),
            "context-1m,compact-2026-01-12,thinking-binding-controls-2026-08-01,oauth-2025-04-20"
        );
    }

    #[test]
    fn block_binding_requires_the_binding_beta() {
        let mut request = CreateMessageRequest::user_text("model", "hi", 16);
        assert!(request.required_betas().is_empty());
        let mut thinking = Thinking::adaptive();
        thinking.extra.insert(
            "block_binding".to_owned(),
            json!({ "prefix_mismatch_behavior": "drop_block" }),
        );
        request.thinking = Some(thinking);
        assert_eq!(request.required_betas(), [ANTHROPIC_THINKING_BINDING_BETA]);
    }

    #[test]
    fn request_betas_merge_with_configured_betas() {
        let client = client_with_betas(&["context-1m"]);
        assert_eq!(client.request_beta_header(&[]).expect("header"), None);
        assert_eq!(
            client.request_beta_header(&["context-1m"]).expect("header"),
            None,
            "configured betas already ride on the default header"
        );
        assert_eq!(
            client
                .request_beta_header(&[ANTHROPIC_THINKING_BINDING_BETA, ANTHROPIC_OAUTH_BETA])
                .expect("header")
                .expect("merged header"),
            HeaderValue::from_static(
                "context-1m,thinking-binding-controls-2026-08-01,oauth-2025-04-20"
            )
        );
    }

    #[test]
    fn message_helpers_extract_text_usage_and_tool_uses() {
        let message: Message = serde_json::from_value(json!({
            "id": "msg_1",
            "type": "message",
            "role": "assistant",
            "model": "claude-sonnet-4-5",
            "stop_reason": "tool_use",
            "content": [
                { "type": "thinking", "thinking": "Zurich first.", "signature": "sig" },
                { "type": "text", "text": "Checking" },
                {
                    "type": "tool_use",
                    "id": "toolu_1",
                    "name": "get_weather",
                    "input": { "city": "Zurich" }
                }
            ],
            "usage": {
                "input_tokens": 3,
                "output_tokens": 4,
                "cache_read_input_tokens": 2,
                "output_tokens_details": { "thinking_tokens": 1 }
            }
        }))
        .expect("message");

        assert_eq!(message.output_text(), "Checking");
        assert_eq!(message.stop_reason, Some(StopReason::ToolUse));
        assert_eq!(
            message.usage.as_ref().and_then(Usage::total_tokens),
            Some(7)
        );
        assert_eq!(
            message.usage.as_ref().and_then(Usage::thinking_tokens),
            Some(1)
        );
        assert_eq!(message.thinking_blocks().count(), 1);
        let tools = message.tool_uses().collect::<Vec<_>>();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "get_weather");
        assert_eq!(
            tools[0].input.and_then(|input| input.get("city")),
            Some(&json!("Zurich"))
        );
    }

    #[test]
    fn model_list_parses_capabilities_and_cursor() {
        let page: ModelListPage = serde_json::from_value(json!({
            "data": [{
                "id": "claude-test",
                "display_name": "Claude Test",
                "max_input_tokens": 200000,
                "max_tokens": 8192,
                "capabilities": {
                    "effort": {
                        "low": { "supported": true },
                        "medium": { "supported": false },
                        "max": { "supported": true }
                    }
                }
            }],
            "first_id": "claude-test",
            "last_id": "claude-test",
            "has_more": true
        }))
        .expect("model list page");

        assert!(page.has_more);
        assert_eq!(page.last_id.as_deref(), Some("claude-test"));
        let effort = page.data[0]
            .capabilities
            .as_ref()
            .and_then(|capabilities| capabilities.effort.as_ref())
            .expect("effort capability");
        assert!(effort.low.as_ref().is_some_and(|item| item.supported));
        assert!(effort.max.as_ref().is_some_and(|item| item.supported));
        assert!(effort.medium.as_ref().is_some_and(|item| !item.supported));
    }

    fn accumulate(frames: &[Value]) -> Result<Option<ApiResponse<Message>>, LlmApiError> {
        let mut accumulator = MessageAccumulator::new(200, HeaderSnapshot::default());
        let mut done = None;
        for frame in frames {
            let event = parse_sse_event(SseEvent {
                data: frame.to_string(),
                ..SseEvent::default()
            })?;
            if let Some(message) = accumulator.push(&event)? {
                done = Some(message);
            }
        }
        Ok(done)
    }

    #[test]
    fn stream_assembles_the_message_a_non_streamed_request_returns() {
        let message = accumulate(&[
            json!({"type": "message_start", "message": {
                "id": "msg_1", "type": "message", "role": "assistant", "model": "m",
                "content": [], "usage": {"input_tokens": 9, "output_tokens": 1}
            }}),
            json!({"type": "content_block_start", "index": 0,
                "content_block": {"type": "thinking", "thinking": "", "signature": ""}}),
            json!({"type": "content_block_delta", "index": 0,
                "delta": {"type": "thinking_delta", "thinking": "Zur"}}),
            json!({"type": "content_block_delta", "index": 0,
                "delta": {"type": "thinking_delta", "thinking": "ich"}}),
            json!({"type": "content_block_delta", "index": 0,
                "delta": {"type": "signature_delta", "signature": "sig"}}),
            json!({"type": "content_block_stop", "index": 0}),
            json!({"type": "ping"}),
            json!({"type": "content_block_start", "index": 1,
                "content_block": {"type": "text", "text": ""}}),
            json!({"type": "content_block_delta", "index": 1,
                "delta": {"type": "text_delta", "text": "Héllo"}}),
            json!({"type": "content_block_delta", "index": 1, "delta": {
                "type": "citations_delta", "citation": {"type": "char_location", "cited_text": "x"}
            }}),
            json!({"type": "content_block_stop", "index": 1}),
            json!({"type": "content_block_start", "index": 2, "content_block": {
                "type": "tool_use", "id": "toolu_1", "name": "get_weather", "input": {}
            }}),
            json!({"type": "content_block_delta", "index": 2,
                "delta": {"type": "input_json_delta", "partial_json": "{\"city\":"}}),
            json!({"type": "content_block_delta", "index": 2,
                "delta": {"type": "input_json_delta", "partial_json": "\"Zurich\"}"}}),
            json!({"type": "content_block_stop", "index": 2}),
            json!({"type": "message_delta",
                "delta": {"stop_reason": "tool_use", "stop_sequence": null},
                "usage": {"output_tokens": 30}}),
            json!({"type": "message_stop"}),
        ])
        .unwrap()
        .expect("complete message");
        assert_eq!(
            message.raw_json,
            json!({
                "id": "msg_1", "type": "message", "role": "assistant", "model": "m",
                "content": [
                    {"type": "thinking", "thinking": "Zurich", "signature": "sig"},
                    {"type": "text", "text": "Héllo", "citations": [
                        {"type": "char_location", "cited_text": "x"}
                    ]},
                    {"type": "tool_use", "id": "toolu_1", "name": "get_weather",
                        "input": {"city": "Zurich"}}
                ],
                "stop_reason": "tool_use", "stop_sequence": null,
                "usage": {"input_tokens": 9, "output_tokens": 30}
            })
        );
        assert_eq!(message.parsed.stop_reason, Some(StopReason::ToolUse));
        assert_eq!(message.parsed.output_text(), "Héllo");
    }

    #[test]
    fn unnamed_block_deltas_append_their_string_fields() {
        let message = accumulate(&[
            json!({"type": "message_start", "message": {"id": "msg_1", "content": []}}),
            json!({"type": "content_block_start", "index": 0,
                "content_block": {"type": "compaction", "content": null}}),
            json!({"type": "content_block_delta", "index": 0,
                "delta": {"type": "compaction_delta", "content": "sum"}}),
            json!({"type": "content_block_delta", "index": 0,
                "delta": {"type": "compaction_delta", "content": "mary"}}),
            json!({"type": "content_block_stop", "index": 0}),
            json!({"type": "message_stop"}),
        ])
        .unwrap()
        .expect("complete message");
        assert_eq!(
            message.raw_json["content"][0],
            json!({"type": "compaction", "content": "summary"})
        );
    }

    #[test]
    fn stream_error_events_keep_the_retry_disposition_of_their_type() {
        let start = json!({"type": "message_start", "message": {"id": "msg_1", "content": []}});
        let overloaded = accumulate(&[
            start.clone(),
            json!({"type": "error", "error": {"type": "overloaded_error", "message": "busy"}}),
        ])
        .unwrap_err();
        assert!(overloaded.retryable());
        let invalid = accumulate(&[
            start,
            json!({"type": "error", "error": {"type": "invalid_request_error", "message": "no"}}),
        ])
        .unwrap_err();
        assert!(!invalid.retryable());
    }

    #[test]
    fn a_stream_without_message_stop_has_no_message() {
        let partial = accumulate(&[
            json!({"type": "message_start", "message": {"id": "msg_1", "content": []}}),
            json!({"type": "content_block_start", "index": 0,
                "content_block": {"type": "text", "text": "hi"}}),
        ])
        .unwrap();
        assert!(partial.is_none());
    }

    #[test]
    fn parse_sse_event_preserves_raw_json_and_event_type() {
        let sse = SseEvent {
            event: Some("content_block_delta".to_string()),
            data: r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hi"}}"#
                .to_string(),
            id: None,
            retry: None,
        };

        let parsed = parse_sse_event(sse).expect("parse");

        assert_eq!(parsed.parsed.r#type, "content_block_delta");
        assert_eq!(parsed.parsed.text_delta(), Some("hi"));
        assert_eq!(
            parsed
                .raw_json
                .as_ref()
                .and_then(|raw| raw.get("delta"))
                .and_then(|delta| delta.get("text"))
                .and_then(Value::as_str),
            Some("hi")
        );
    }
}
