mod config;
#[allow(unused_imports)]
pub use config::{
    anthropic_messages_live_client, anthropic_messages_live_config, anthropic_messages_live_model,
    deepseek_completions_live_model, env_or_dotenv_var, openai_completions_live_client,
    openai_completions_live_model, openai_responses_live_client, openai_responses_live_model,
};

use std::{collections::BTreeMap, sync::Arc, time::Duration};

#[allow(dead_code)]
pub mod caching;
#[allow(dead_code)]
pub mod media;
#[allow(dead_code)]
pub mod tool_media;

use async_trait::async_trait;
use harness::{ModelSelection, ProviderApiKind, ProviderParams, storage::BlobStore};
use llm_clients::{
    ApiResponse, LlmApiError,
    anthropic::messages::{self as am},
    openai::{
        completions::{Client as CompletionsClient, Completion, CreateCompletionRequest},
        responses::{
            Client, CompactResponse, CompactResponseRequest, CreateResponseRequest, Response,
        },
    },
};
use llm_runtime::{
    AnthropicMessagesApi, AnthropicMessagesParams, OpenAiCompletionsApi,
    OpenAiCompletionsLlmAdapter, OpenAiCompletionsParams, OpenAiResponsesApi,
    OpenAiResponsesParams, ResolvedEndpoint, ResolvedModelProvider, ResolvedProviderAuth,
    StaticModelProviders,
};

const MAX_LIVE_ATTEMPTS: usize = 3;

#[allow(dead_code)]
pub fn openai_params(params: &OpenAiResponsesParams) -> ProviderParams {
    ProviderParams::new(
        ProviderApiKind::OpenAiResponses,
        serde_json::to_value(params).expect("serialize params"),
    )
}

#[allow(dead_code)]
pub fn anthropic_params(params: &AnthropicMessagesParams) -> ProviderParams {
    ProviderParams::new(
        ProviderApiKind::AnthropicMessages,
        serde_json::to_value(params).expect("serialize params"),
    )
}

/// The model of the Chat Completions suites. DeepSeek is what this API is mostly used
/// for; OpenAI serves its current models with tools only over Responses.
#[allow(dead_code)]
pub fn deepseek_live_model() -> ModelSelection {
    ModelSelection {
        api_kind: ProviderApiKind::OpenAiCompletions,
        provider_id: "deepseek".to_owned(),
        model: deepseek_completions_live_model(),
    }
}

#[allow(dead_code)]
pub fn deepseek_live_adapter(blobs: Arc<dyn BlobStore>) -> OpenAiCompletionsLlmAdapter {
    let api_key = env_or_dotenv_var("DEEPSEEK_API_KEY")
        .expect("DEEPSEEK_API_KEY must be set in env or root .env");
    let base_url = env_or_dotenv_var("DEEPSEEK_BASE_URL")
        .unwrap_or_else(|_| "https://api.deepseek.com".to_owned());
    let endpoint = ResolvedEndpoint::new(
        &base_url,
        &BTreeMap::new(),
        ["openai:completions".to_owned()],
    )
    .expect("DeepSeek endpoint");
    let providers = StaticModelProviders::new().with_provider(
        "deepseek",
        ResolvedModelProvider {
            auth: Some(ResolvedProviderAuth::api_key(api_key)),
            endpoint: Some(endpoint),
        },
    );
    // The provider record supplies the address and the key.
    let client =
        CompletionsClient::new(llm_clients::openai::completions::Config::without_api_key())
            .expect("base completion client");
    OpenAiCompletionsLlmAdapter::new(retrying_openai_completions_client(client), blobs)
        .with_provider_key_resolver(Arc::new(providers))
        .with_debug_dumps(true)
}

#[allow(dead_code)]
pub fn openai_completions_params(params: &OpenAiCompletionsParams) -> ProviderParams {
    ProviderParams::new(
        ProviderApiKind::OpenAiCompletions,
        serde_json::to_value(params).expect("serialize params"),
    )
}

#[allow(dead_code)]
pub fn retrying_openai_completions_client(
    client: CompletionsClient,
) -> Arc<dyn OpenAiCompletionsApi> {
    Arc::new(RetryingOpenAiCompletionsClient { client })
}

struct RetryingOpenAiCompletionsClient {
    client: CompletionsClient,
}

#[async_trait]
impl OpenAiCompletionsApi for RetryingOpenAiCompletionsClient {
    async fn create(
        &self,
        request: CreateCompletionRequest,
        auth: Option<llm_clients::RequestAuth<'_>>,
        endpoint: Option<&llm_clients::EndpointOverride>,
    ) -> Result<ApiResponse<Completion>, LlmApiError> {
        let mut attempt = 0;
        loop {
            match self
                .client
                .create_with_transport(request.clone(), auth, endpoint)
                .await
            {
                Ok(response) => return Ok(response),
                Err(error) if should_retry(&error, attempt) => {
                    sleep_before_retry(&error, attempt, "openai:completions create");
                    attempt += 1;
                }
                Err(error) => return Err(error),
            }
        }
    }
}

#[allow(dead_code)]
pub fn retrying_anthropic_messages_client(client: am::Client) -> Arc<dyn AnthropicMessagesApi> {
    Arc::new(RetryingAnthropicMessagesClient { client })
}

struct RetryingAnthropicMessagesClient {
    client: am::Client,
}

#[async_trait]
impl AnthropicMessagesApi for RetryingAnthropicMessagesClient {
    async fn create(
        &self,
        request: am::CreateMessageRequest,
        auth: Option<llm_clients::RequestAuth<'_>>,
    ) -> Result<ApiResponse<am::Message>, LlmApiError> {
        let mut attempt = 0;
        loop {
            match self.client.create_with_auth(request.clone(), auth).await {
                Ok(response) => return Ok(response),
                Err(error) if should_retry(&error, attempt) => {
                    sleep_before_retry(&error, attempt, "anthropic:messages create");
                    attempt += 1;
                }
                Err(error) => return Err(error),
            }
        }
    }
}

#[allow(dead_code)]
pub fn retrying_openai_responses_client(client: Client) -> Arc<dyn OpenAiResponsesApi> {
    Arc::new(RetryingOpenAiResponsesClient { client })
}

/// For suites that drive the harness runner, which builds its own requests:
/// asks OpenAI to keep nothing and answer without streaming.
#[allow(dead_code)]
pub fn unstored_openai_responses_client(client: Client) -> Arc<dyn OpenAiResponsesApi> {
    Arc::new(UnstoredOpenAiResponsesClient {
        inner: RetryingOpenAiResponsesClient { client },
    })
}

struct RetryingOpenAiResponsesClient {
    client: Client,
}

struct UnstoredOpenAiResponsesClient {
    inner: RetryingOpenAiResponsesClient,
}

#[async_trait]
impl OpenAiResponsesApi for UnstoredOpenAiResponsesClient {
    async fn create(
        &self,
        mut request: CreateResponseRequest,
        auth: Option<llm_clients::RequestAuth<'_>>,
        endpoint: Option<&llm_clients::EndpointOverride>,
    ) -> Result<ApiResponse<Response>, LlmApiError> {
        request.store = Some(false);
        request.stream = Some(false);
        self.inner.create(request, auth, endpoint).await
    }

    async fn compact(
        &self,
        request: CompactResponseRequest,
        auth: Option<llm_clients::RequestAuth<'_>>,
        endpoint: Option<&llm_clients::EndpointOverride>,
    ) -> Result<ApiResponse<CompactResponse>, LlmApiError> {
        self.inner.compact(request, auth, endpoint).await
    }
}

#[async_trait]
impl OpenAiResponsesApi for RetryingOpenAiResponsesClient {
    async fn create(
        &self,
        request: CreateResponseRequest,
        auth: Option<llm_clients::RequestAuth<'_>>,
        endpoint: Option<&llm_clients::EndpointOverride>,
    ) -> Result<ApiResponse<Response>, LlmApiError> {
        let mut attempt = 0;
        loop {
            match self
                .client
                .create_with_transport(request.clone(), auth, endpoint)
                .await
            {
                Ok(response) => return Ok(response),
                Err(error) if should_retry(&error, attempt) => {
                    sleep_before_retry(&error, attempt, "openai:responses create");
                    attempt += 1;
                }
                Err(error) => return Err(error),
            }
        }
    }

    async fn compact(
        &self,
        request: CompactResponseRequest,
        auth: Option<llm_clients::RequestAuth<'_>>,
        endpoint: Option<&llm_clients::EndpointOverride>,
    ) -> Result<ApiResponse<CompactResponse>, LlmApiError> {
        let mut attempt = 0;
        loop {
            match self
                .client
                .compact_with_transport(request.clone(), auth, endpoint)
                .await
            {
                Ok(response) => return Ok(response),
                Err(error) if should_retry(&error, attempt) => {
                    sleep_before_retry(&error, attempt, "openai:responses compact");
                    attempt += 1;
                }
                Err(error) => return Err(error),
            }
        }
    }
}

fn should_retry(error: &LlmApiError, attempt: usize) -> bool {
    attempt + 1 < MAX_LIVE_ATTEMPTS
        && match error {
            LlmApiError::HttpStatus(error) => error.retryable,
            LlmApiError::Transport(error) => error.retryable,
            LlmApiError::Stream(error) => error.retryable,
            _ => false,
        }
}

fn sleep_before_retry(error: &LlmApiError, attempt: usize, operation: &str) {
    let delay = retry_delay(error, attempt);
    eprintln!(
        "retrying live {operation} after retryable error (attempt {}/{}): {error}",
        attempt + 1,
        MAX_LIVE_ATTEMPTS
    );
    std::thread::sleep(delay);
}

fn retry_delay(error: &LlmApiError, attempt: usize) -> Duration {
    if let LlmApiError::HttpStatus(error) = error
        && let Some(retry_after) = error.retry_after
    {
        return retry_after.min(Duration::from_secs(5));
    }
    Duration::from_millis(750 * (1 << attempt.min(2)))
}

#[allow(dead_code)]
pub async fn content_text(
    blobs: &dyn harness::storage::BlobStore,
    content: &harness::ContentRef,
) -> String {
    api_projection::project_content_text(blobs, content)
        .await
        .expect("project assistant content")
        .expect("assistant text")
}
