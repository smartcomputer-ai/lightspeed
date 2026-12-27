//! OpenAI Chat Completions adapter.
//!
//! Chat Completions has a message-oriented wire format distinct from the
//! Responses API. This adapter lowers harness context directly into native
//! messages and preserves native tool-call objects for exact replay.

use std::{collections::BTreeMap, sync::Arc};

mod streaming;

use async_trait::async_trait;
use harness::{
    CompactionPolicy, ContextCompactionRequest, ContextCompactionResult, ContextCompactionStatus,
    ContextCompactionTask, ContextEntry, ContextEntryInput, ContextEntryKind, ContextEntrySource,
    ContextMessageRole, LlmFinish, LlmGenerationFacts, LlmGenerationRequest, LlmGenerationResult,
    LlmGenerationStatus, LlmRequest, LlmUsage, ModelSelection,
    OPENAI_COMPLETIONS_COMPACTION_PROVIDER_KIND, ObservedToolCall, ProviderApiKind,
    RemoteMcpExecution, RemoteMcpExposure, RunId, TokenEstimate, TokenEstimateQuality, ToolCallId,
    ToolKind, ToolName, storage::BlobStore,
};
use llm_clients::{ApiResponse, openai::completions as oai_c};
use serde_json::{Value, json};

use crate::tool_catalog::LoweredToolChoice;
use crate::{
    blob_io::{put_json, put_text, read_json, read_text},
    draft_preview::DraftPreview,
    error::{LlmAdapterError, LlmAdapterResult},
    executor::{LlmCompactionAdapter, LlmGenerationAdapter},
    mcp::{McpInventoryResolver, UnconfiguredMcpInventoryResolver, injected_runtime_tools},
    media::{HistoryMedia, MediaInputs, MediaRoute, MediaTreatment},
    params::{openai_completions_params, validate_openai_reasoning_effort},
    provider_keys::{ModelProviderResolver, resolve_model_provider},
    result::{
        LlmGenerationExecution, PositionForm, RequestPositions, cited_positions,
        debug_dump_request, entries_at_positions, fail_on_invalid_response, log_input_rejection,
        log_request_rejection, partial_output_entries, store_debug_dumps, truncation_failure_text,
    },
};

pub use llm_clients::content::{
    OPENAI_COMPLETIONS_MESSAGE_PROVIDER_KIND, OPENAI_COMPLETIONS_REASONING_PROVIDER_KIND,
};
pub const OPENAI_COMPLETIONS_TOOL_CALL_PROVIDER_KIND: &str = "openai.completions.tool_call";

const MEDIA_TYPE_JSON: &str = "application/json";
const MEDIA_TYPE_TEXT: &str = "text/plain";
const DEFAULT_COMPACTION_MAX_TOKENS: u64 = 2048;
const COMPACTION_INSTRUCTION: &str = "Summarize the conversation above for context compaction. \
Capture the user's goals, decisions made, work completed, important tool results, and open \
questions. The summary will replace the prior conversation history, so include everything needed \
to continue seamlessly. Reply with the summary only.";

/// Wire-level differences within the nominally OpenAI-compatible Chat
/// Completions family. This deliberately derives from the selected provider,
/// not its endpoint, so transport configuration remains outside durable model
/// and request state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CompletionDialect {
    OpenAi,
    DeepSeek,
    OpenRouter,
    TrustedRouter,
    Compatible,
}

impl CompletionDialect {
    fn for_provider(provider_id: &str) -> Self {
        match provider_id.to_ascii_lowercase().as_str() {
            "openai" => Self::OpenAi,
            "deepseek" => Self::DeepSeek,
            "openrouter" => Self::OpenRouter,
            "trustedrouter" => Self::TrustedRouter,
            _ => Self::Compatible,
        }
    }

    /// How a rejection on this route writes an index into the `messages` array
    /// this adapter sent, or nothing when a position it cites may count some
    /// other array.
    ///
    /// OpenAI cites its own request three ways: `messages[3].content`,
    /// `messages.[3].role` and, from schema validation, `messages.3.content`.
    /// DeepSeek and other compatible servers answer in the wire's bracketed
    /// forms, as in `Failed to deserialize the JSON body into the target type:
    /// messages[0]: unknown variant`. A dotted path from them is not read: it is
    /// how Anthropic writes a position, and behind a compatible endpoint it may
    /// be an upstream's, counted in a request the endpoint rewrote. OpenRouter
    /// and TrustedRouter always relay an upstream they translated the request
    /// for, so nothing they cite is attributed.
    fn rejection_position_forms(self) -> &'static [PositionForm] {
        match self {
            Self::OpenAi => &[
                PositionForm::Bracketed,
                PositionForm::DottedBracket,
                PositionForm::Dotted,
            ],
            Self::DeepSeek | Self::Compatible => {
                &[PositionForm::Bracketed, PositionForm::DottedBracket]
            }
            Self::OpenRouter | Self::TrustedRouter => &[],
        }
    }

    fn instruction_role(self) -> &'static str {
        match self {
            Self::OpenAi | Self::OpenRouter => "developer",
            Self::DeepSeek | Self::TrustedRouter | Self::Compatible => "system",
        }
    }

    fn uses_max_completion_tokens(self) -> bool {
        matches!(self, Self::OpenAi | Self::OpenRouter)
    }

    /// How this route takes images and PDFs when nothing records what the
    /// run's model reads, for a request generated for `current_run` (`None`
    /// when the request belongs to no run). Recorded input types replace this
    /// default, see [`crate::media::route_for`].
    ///
    /// This is a fact about the endpoint's wire format, not about any model:
    /// which models read images is the model catalog's to say. DeepSeek,
    /// TrustedRouter and other compatible endpoints are not sent PDFs: the
    /// `file` content part is OpenAI's own extension, which most compatible
    /// servers reject, while `image_url` parts are widely accepted. OpenAI and
    /// OpenRouter take both. Otherwise the provider judges what its model reads.
    fn media_route(self, model: &ModelSelection, current_run: Option<RunId>) -> MediaRoute<'_> {
        match self {
            Self::DeepSeek | Self::TrustedRouter | Self::Compatible => MediaRoute::Limited {
                model: &model.model,
                accepts: MediaInputs::IMAGES,
                current_run,
            },
            Self::OpenAi | Self::OpenRouter => MediaRoute::Native,
        }
    }
}

/// The route of a request on `model`: what the run records the model reads
/// when known, else the dialect's default, see [`CompletionDialect::media_route`],
/// with media the run did not bring treated as `history` says.
fn request_media_route<'a>(
    dialect: CompletionDialect,
    model: &'a ModelSelection,
    input_types: Option<&std::collections::BTreeSet<harness::ModelInputType>>,
    current_run: Option<RunId>,
    history: HistoryMedia,
) -> MediaRoute<'a> {
    crate::media::route_for(
        &model.model,
        input_types,
        dialect.media_route(model, current_run),
        current_run,
    )
    .with_history_media(history, &model.model, current_run)
}

#[async_trait]
pub trait OpenAiCompletionsApi: Send + Sync {
    async fn create(
        &self,
        request: oai_c::CreateCompletionRequest,
        auth: Option<llm_clients::RequestAuth<'_>>,
        endpoint: Option<&llm_clients::EndpointOverride>,
    ) -> Result<ApiResponse<oai_c::Completion>, llm_clients::LlmApiError>;

    /// Every generation goes through this. The default answers with one
    /// complete completion, which suits a client that cannot stream.
    async fn generate_stream(
        &self,
        request: oai_c::CreateCompletionRequest,
        auth: Option<llm_clients::RequestAuth<'_>>,
        endpoint: Option<&llm_clients::EndpointOverride>,
    ) -> Result<oai_c::GenerationResponse, llm_clients::LlmApiError> {
        self.create(request, auth, endpoint)
            .await
            .map(|response| oai_c::GenerationResponse::Complete(Box::new(response)))
    }
}

#[async_trait]
impl OpenAiCompletionsApi for oai_c::Client {
    async fn create(
        &self,
        request: oai_c::CreateCompletionRequest,
        auth: Option<llm_clients::RequestAuth<'_>>,
        endpoint: Option<&llm_clients::EndpointOverride>,
    ) -> Result<ApiResponse<oai_c::Completion>, llm_clients::LlmApiError> {
        oai_c::Client::create_with_transport(self, request, auth, endpoint).await
    }

    async fn generate_stream(
        &self,
        request: oai_c::CreateCompletionRequest,
        auth: Option<llm_clients::RequestAuth<'_>>,
        endpoint: Option<&llm_clients::EndpointOverride>,
    ) -> Result<oai_c::GenerationResponse, llm_clients::LlmApiError> {
        oai_c::Client::generate_stream(self, request, auth, endpoint).await
    }
}

#[derive(Clone)]
pub struct OpenAiCompletionsLlmAdapter {
    client: Arc<dyn OpenAiCompletionsApi>,
    blobs: Arc<dyn BlobStore>,
    /// Store the raw provider request and response of every generation as
    /// unrooted debug blobs. Off by default: each request carries the whole
    /// context, so the dumps grow quadratically with turn count.
    debug_dumps: bool,
    /// Strict provider resolution: auth always comes from the resolver. Left
    /// unset, requests carry the key the client was configured with.
    provider_keys: Option<Arc<dyn ModelProviderResolver>>,
    inventory: Arc<dyn McpInventoryResolver>,
}

impl OpenAiCompletionsLlmAdapter {
    pub fn new(client: Arc<dyn OpenAiCompletionsApi>, blobs: Arc<dyn BlobStore>) -> Self {
        Self {
            client,
            blobs,
            debug_dumps: false,
            provider_keys: None,
            inventory: Arc::new(UnconfiguredMcpInventoryResolver),
        }
    }

    /// The context entries at the `messages` position a rejection cites, logged
    /// beside where every entry was lowered. Empty when it cites none.
    async fn rejected_entries(
        &self,
        request: &LlmGenerationRequest,
        rejection: &llm_clients::ProviderHttpError,
        route: MediaRoute<'_>,
    ) -> Vec<harness::ContextEntryId> {
        let dialect = CompletionDialect::for_provider(&request.request.model.provider_id);
        match materialize_messages_tracked(
            self.blobs.as_ref(),
            &request.request.context.entries,
            dialect,
            route,
        )
        .await
        {
            Ok((_, positions)) => {
                let cited = entries_at_positions(
                    &positions,
                    &rejected_message_positions(dialect, rejection),
                );
                log_request_rejection(request, "messages", &positions, &cited, &rejection.message);
                cited
            }
            Err(error) => {
                tracing::warn!(%error, "could not map a rejected Completions request");
                Vec::new()
            }
        }
    }

    /// Enable or disable storing raw provider request/response dumps.
    pub fn with_debug_dumps(mut self, enabled: bool) -> Self {
        self.debug_dumps = enabled;
        self
    }

    pub fn with_provider_key_resolver(
        mut self,
        provider_keys: Arc<dyn ModelProviderResolver>,
    ) -> Self {
        self.provider_keys = Some(provider_keys);
        self
    }

    pub fn with_mcp_inventory_resolver(mut self, inventory: Arc<dyn McpInventoryResolver>) -> Self {
        self.inventory = inventory;
        self
    }

    pub async fn materialize_create_request(
        &self,
        request: &LlmRequest,
    ) -> LlmAdapterResult<oai_c::CreateCompletionRequest> {
        materialize_create_request_with_inventory(
            self.blobs.as_ref(),
            self.inventory.as_ref(),
            request,
        )
        .await
    }

    pub async fn materialize_compact_request(
        &self,
        task: &ContextCompactionTask,
    ) -> LlmAdapterResult<oai_c::CreateCompletionRequest> {
        materialize_compact_request(self.blobs.as_ref(), task).await
    }
}

#[async_trait]
impl LlmGenerationAdapter for OpenAiCompletionsLlmAdapter {
    async fn generate_previewed(
        &self,
        request: &LlmGenerationRequest,
        preview: &mut DraftPreview,
        history_media: HistoryMedia,
    ) -> LlmAdapterResult<LlmGenerationExecution> {
        if request.request.model.api_kind != ProviderApiKind::OpenAiCompletions {
            return Err(LlmAdapterError::RequestKindMismatch {
                message: format!(
                    "expected OpenAiCompletions request, got {:?}",
                    request.request.model.api_kind
                ),
            });
        }
        let mcp = crate::mcp::RequestMcp::new(self.inventory.as_ref(), None)
            .for_session(&request.session_id);
        let mut catalog = crate::tool_catalog::ToolCatalog::resolve_for_request(
            self.blobs.as_ref(),
            &request.request,
        )
        .await?;
        let mut provider_request = materialize_request_with_catalog(
            self.blobs.as_ref(),
            &mcp,
            &request.request,
            &mut catalog,
            Some(request.run_id),
            history_media,
        )
        .await
        .inspect_err(|error| log_input_rejection(request, error))?;
        let notice = mcp
            .notice(self.blobs.as_ref(), &request.request.context)
            .await?;
        if let Some((text, _)) = &notice {
            provider_request
                .messages
                .push(text_message("user", text.clone()));
        }

        // Route every turn of a session to the same prompt cache.
        provider_request.prompt_cache_key =
            Some(crate::prompt_cache::prompt_cache_key(&request.session_id));
        let provider =
            resolve_model_provider(self.provider_keys.as_deref(), &request.request.model).await?;
        let request_dump = debug_dump_request(self.debug_dumps, &provider_request)?;
        let response = match self
            .client
            .generate_stream(
                provider_request,
                provider.as_ref().map(|provider| provider.as_request_auth()),
                provider
                    .as_ref()
                    .and_then(|provider| provider.endpoint.as_ref())
                    .map(|endpoint| &endpoint.transport),
            )
            .await
        {
            Ok(oai_c::GenerationResponse::Complete(response)) => Ok(*response),
            Ok(oai_c::GenerationResponse::Streaming {
                stream,
                accumulator,
            }) => streaming::collect(*stream, accumulator, preview).await,
            Err(error) => Err(error),
        };
        let response = match response {
            Ok(response) => response,
            Err(error) => {
                // The same route as the rejected request, so positions line up.
                let route = request_media_route(
                    CompletionDialect::for_provider(&request.request.model.provider_id),
                    &request.request.model,
                    request.request.input_types.as_ref(),
                    Some(request.run_id),
                    history_media,
                );
                let rejected_entry_ids = match error.request_rejection() {
                    Some(rejection) => self.rejected_entries(request, rejection, route).await,
                    None => Vec::new(),
                };
                return Err(LlmAdapterError::Provider {
                    source: Box::new(error),
                    rejected_entry_ids,
                    sent_history_media: route.sends_history_media(
                        &request.request.context.entries,
                        Some(request.run_id),
                    ),
                });
            }
        };
        reject_failure_finish(&response)?;
        let parsed = result_from_response(self.blobs.as_ref(), request, &response).await;
        let mut result = fail_on_invalid_response(
            parsed,
            self.blobs.as_ref(),
            request,
            &response.parsed.id,
            response.parsed.usage.as_ref().map(llm_usage),
        )
        .await?;
        catalog.normalize(&mut result);
        if let Some((_, entry)) = notice {
            result.context_entries.insert(0, entry);
        }
        let debug_dumps = store_debug_dumps(
            self.blobs.as_ref(),
            request_dump,
            &response.raw_json,
            request,
            "openai_completions",
        )
        .await?;
        Ok(LlmGenerationExecution {
            result,
            debug_dumps,
        })
    }
}

#[async_trait]
impl LlmCompactionAdapter for OpenAiCompletionsLlmAdapter {
    fn blobs(&self) -> Option<&dyn BlobStore> {
        Some(self.blobs.as_ref())
    }

    async fn compact_context(
        &self,
        request: ContextCompactionRequest,
    ) -> LlmAdapterResult<ContextCompactionResult> {
        if request.request.model.api_kind != ProviderApiKind::OpenAiCompletions {
            return Err(LlmAdapterError::RequestKindMismatch {
                message: format!(
                    "expected OpenAiCompletions compaction task, got {:?}",
                    request.request.model.api_kind
                ),
            });
        }
        let mut provider_request = self.materialize_compact_request(&request.request).await?;
        let provider =
            resolve_model_provider(self.provider_keys.as_deref(), &request.request.model).await?;
        let auth = || provider.as_ref().map(|provider| provider.as_request_auth());
        let endpoint = provider
            .as_ref()
            .and_then(|provider| provider.endpoint.as_ref())
            .map(|endpoint| &endpoint.transport);
        let thinking_key = compaction_thinking_off(
            CompletionDialect::for_provider(&request.request.model.provider_id),
            &request.request.model.model,
        )
        .map(|(key, _)| key);
        let response = match thinking_key {
            None => {
                self.client
                    .create(provider_request, auth(), endpoint)
                    .await?
            }
            Some(key) => match self
                .client
                .create(provider_request.clone(), auth(), endpoint)
                .await
            {
                Err(error) if refuses_as_invalid(&error) => {
                    provider_request.extra.remove(key);
                    self.client
                        .create(provider_request, auth(), endpoint)
                        .await?
                }
                result => result?,
            },
        };
        reject_failure_finish(&response)?;
        result_from_compact_response(self.blobs.as_ref(), &request, &response).await
    }
}

/// The provider request for `request` outside any run. With no current run,
/// a limited route has nothing to refuse and omits all media it does not take.
pub async fn materialize_create_request(
    blobs: &dyn BlobStore,
    request: &LlmRequest,
) -> LlmAdapterResult<oai_c::CreateCompletionRequest> {
    materialize_create_request_with_inventory(blobs, &UnconfiguredMcpInventoryResolver, request)
        .await
}

async fn materialize_create_request_with_inventory(
    blobs: &dyn BlobStore,
    inventory: &dyn McpInventoryResolver,
    request: &LlmRequest,
) -> LlmAdapterResult<oai_c::CreateCompletionRequest> {
    let mut catalog = crate::tool_catalog::ToolCatalog::resolve_for_request(blobs, request).await?;
    materialize_request_with_catalog(
        blobs,
        inventory,
        request,
        &mut catalog,
        None,
        HistoryMedia::Sent,
    )
    .await
}

/// `current_run` is the run the request is generated for, which decides what
/// a limited route refuses, see [`MediaRoute`]; `history` says what becomes
/// of media that run did not bring.
async fn materialize_request_with_catalog(
    blobs: &dyn BlobStore,
    inventory: &dyn McpInventoryResolver,
    request: &LlmRequest,
    catalog: &mut crate::tool_catalog::ToolCatalog,
    current_run: Option<RunId>,
    history: HistoryMedia,
) -> LlmAdapterResult<oai_c::CreateCompletionRequest> {
    if matches!(
        request.compaction,
        Some(CompactionPolicy::ProviderTriggered { .. })
    ) {
        return Err(LlmAdapterError::InvalidProviderRequest {
            message: "Chat Completions does not support provider-triggered compaction".to_owned(),
        });
    }

    let dialect = CompletionDialect::for_provider(&request.model.provider_id);
    let media_route = request_media_route(
        dialect,
        &request.model,
        request.input_types.as_ref(),
        current_run,
        history,
    );
    let params = openai_completions_params(request.params.as_ref())?;
    validate_dialect_capabilities(request, &params, dialect)?;
    media_route.reject_current_run_media(&request.context.entries)?;
    let mut extra = params.extra;
    let service_tier = crate::params::take_openai_service_tier(&mut extra, params.service_tier)?
        .or(crate::params::openai_processing_service_tier(
            &request.model.provider_id,
            request.processing_tier,
        )?);
    let reasoning_effort =
        materialize_reasoning_effort(request.reasoning_effort.as_deref(), dialect, &mut extra)?;
    let parallel_tool_calls = params.parallel_tool_calls.or(request.parallel_tool_use);

    let tools = materialize_tools(inventory, catalog).await?;
    let (max_tokens, max_completion_tokens) = if dialect.uses_max_completion_tokens() {
        (None, request.output_limit.map(u64::from))
    } else {
        (request.output_limit.map(u64::from), None)
    };

    Ok(oai_c::CreateCompletionRequest {
        model: request.model.model.clone(),
        messages: materialize_messages(blobs, &request.context.entries, dialect, media_route)
            .await?,
        tools,
        tool_choice: materialize_tool_choice(
            catalog.tool_choice(request.tool_choice.as_ref())?.as_ref(),
            dialect,
            &extra,
        )?,
        response_format: params.response_format,
        temperature: optional_f64(params.temperature.as_ref(), "temperature")?,
        top_p: optional_f64(params.top_p.as_ref(), "top_p")?,
        max_tokens,
        max_completion_tokens,
        stop: params.stop,
        parallel_tool_calls,
        store: params.store,
        stream: Some(false),
        service_tier,
        stream_options: None,
        metadata: non_empty_map(params.metadata),
        reasoning_effort,
        extra,
        prompt_cache_key: None,
    })
}

pub async fn materialize_compact_request(
    blobs: &dyn BlobStore,
    task: &ContextCompactionTask,
) -> LlmAdapterResult<oai_c::CreateCompletionRequest> {
    let dialect = CompletionDialect::for_provider(&task.model.provider_id);
    // Compaction belongs to no run, so a limited route omits every media
    // entry it does not take and refuses none.
    let media_route = request_media_route(
        dialect,
        &task.model,
        task.input_types.as_ref(),
        None,
        HistoryMedia::Sent,
    );
    let mut messages =
        materialize_messages(blobs, &task.context.entries, dialect, media_route).await?;
    messages.push(oai_c::CompletionMessage::user(compaction_instruction(
        task.target_tokens,
    )));
    let output_limit = Some(
        task.target_tokens
            .map(u64::from)
            .unwrap_or(DEFAULT_COMPACTION_MAX_TOKENS),
    );
    let (max_tokens, max_completion_tokens) = if dialect.uses_max_completion_tokens() {
        (None, output_limit)
    } else {
        (output_limit, None)
    };
    let extra = compaction_thinking_off(dialect, &task.model.model)
        .map(|(key, value)| (key.to_owned(), value))
        .into_iter()
        .collect();
    Ok(oai_c::CreateCompletionRequest {
        model: task.model.model.clone(),
        messages,
        max_tokens,
        max_completion_tokens,
        stream: Some(false),
        extra,
        ..Default::default()
    })
}

/// The provider parameter that turns thinking off for a compaction, when the
/// model is known to think by default. Thinking slows a summary down and spends
/// its output budget, and the call is not streamed, so a long one runs silent.
/// Off the DeepSeek route the model name decides: a proxy such as LiteLLM serves
/// these models under a provider id of its own. Each family takes its own switch,
/// and a backend that refuses it gets the request again without it.
fn compaction_thinking_off(
    dialect: CompletionDialect,
    model: &str,
) -> Option<(&'static str, Value)> {
    let disabled = || ("thinking", json!({"type": "disabled"}));
    match dialect {
        CompletionDialect::DeepSeek => return Some(disabled()),
        CompletionDialect::TrustedRouter | CompletionDialect::Compatible => {}
        CompletionDialect::OpenAi | CompletionDialect::OpenRouter => return None,
    }
    let name = model
        .rsplit('/')
        .next()
        .unwrap_or(model)
        .to_ascii_lowercase();
    if name.starts_with("deepseek") || name.starts_with("glm-") {
        Some(disabled())
    } else if name.starts_with("qwen3") {
        Some(("enable_thinking", json!(false)))
    } else {
        None
    }
}

/// A refusal of the request as invalid, which an unknown parameter draws. A
/// context overflow is not one: rolling compaction answers it with a smaller chunk.
fn refuses_as_invalid(error: &llm_clients::LlmApiError) -> bool {
    error
        .request_rejection()
        .is_some_and(|rejection| rejection.kind == llm_clients::ProviderFailureKind::InvalidRequest)
}

fn compaction_instruction(target_tokens: Option<u32>) -> String {
    match target_tokens {
        Some(tokens) => format!("{COMPACTION_INSTRUCTION} Keep the summary under {tokens} tokens."),
        None => COMPACTION_INSTRUCTION.to_owned(),
    }
}

/// The `messages` indexes a Chat Completions rejection cites, in the forms the
/// route's [dialect](CompletionDialect::rejection_position_forms) writes. The
/// error's `param` decides when it names a message, as OpenAI's
/// `messages.[3].role` does; the message text is read when it does not. The
/// index counts the instruction message this adapter puts first.
fn rejected_message_positions(
    dialect: CompletionDialect,
    rejection: &llm_clients::ProviderHttpError,
) -> Vec<usize> {
    let forms = dialect.rejection_position_forms();
    let param = rejection
        .raw_json
        .as_ref()
        .and_then(|body| body.pointer("/error/param"))
        .and_then(Value::as_str)
        .map(|param| cited_positions(param, "messages", forms))
        .unwrap_or_default();
    if param.is_empty() {
        cited_positions(&rejection.message, "messages", forms)
    } else {
        param
    }
}

async fn materialize_messages(
    blobs: &dyn BlobStore,
    entries: &[ContextEntry],
    dialect: CompletionDialect,
    media_route: MediaRoute<'_>,
) -> LlmAdapterResult<Vec<oai_c::CompletionMessage>> {
    Ok(
        materialize_messages_tracked(blobs, entries, dialect, media_route)
            .await?
            .0,
    )
}

/// [`materialize_messages`] plus the message each entry landed in.
async fn materialize_messages_tracked(
    blobs: &dyn BlobStore,
    entries: &[ContextEntry],
    dialect: CompletionDialect,
    media_route: MediaRoute<'_>,
) -> LlmAdapterResult<(Vec<oai_c::CompletionMessage>, RequestPositions)> {
    let mut messages = Vec::new();
    let mut positions = RequestPositions::with_capacity(entries.len());
    let mut last_assistant_source: Option<ContextEntrySource> = None;
    let mut media = crate::media::RequestMedia::prepare(blobs, entries, media_route).await?;

    let mut instruction_layers = Vec::new();
    for entry in entries {
        if matches!(entry.kind, ContextEntryKind::Instructions) {
            reject_foreign_provider_kind(entry)?;
            let text = read_text(blobs, &entry.content.content_ref).await?;
            if !text.trim().is_empty() {
                instruction_layers.push(text);
                positions.push((entry.entry_id, 0));
            }
        }
    }
    if !instruction_layers.is_empty() {
        messages.push(text_message(
            dialect.instruction_role(),
            instruction_layers.join("\n\n"),
        ));
    }

    for entry in entries {
        match &entry.kind {
            ContextEntryKind::Instructions => continue,
            ContextEntryKind::ToolCall { .. } => {
                require_completions_provider_kind(entry)?;
                let raw = read_json(blobs, &entry.content.content_ref).await?;
                let mut tool_call: oai_c::CompletionToolCall = serde_json::from_value(raw)
                    .map_err(|error| LlmAdapterError::InvalidProviderRequest {
                        message: format!(
                            "Chat Completions tool-call entry {} is invalid: {error}",
                            entry.entry_id
                        ),
                    })?;
                if let Some(function) = tool_call.function.as_mut() {
                    crate::tool_arguments::replayable(&mut function.arguments);
                }
                let can_fold = messages
                    .last()
                    .is_some_and(|message: &oai_c::CompletionMessage| message.role == "assistant")
                    && last_assistant_source
                        .as_ref()
                        .is_some_and(|source| same_assistant_turn(source, &entry.source));
                if can_fold {
                    messages
                        .last_mut()
                        .expect("assistant present")
                        .tool_calls
                        .get_or_insert_with(Vec::new)
                        .push(tool_call);
                } else {
                    let mut message = assistant_shell(dialect);
                    message.tool_calls = Some(vec![tool_call]);
                    messages.push(message);
                }
                last_assistant_source = Some(entry.source.clone());
            }
            ContextEntryKind::ReasoningState
                if entry.content.provider_kind.as_deref()
                    == Some(OPENAI_COMPLETIONS_REASONING_PROVIDER_KIND) =>
            {
                require_completions_provider_kind(entry)?;
                if entry.content.media_type.as_deref() != Some(MEDIA_TYPE_JSON) {
                    return Err(LlmAdapterError::InvalidProviderRequest {
                        message: format!(
                            "Chat Completions native entry {} must contain JSON",
                            entry.entry_id
                        ),
                    });
                }
                let raw = read_json(blobs, &entry.content.content_ref).await?;
                let Some(state) = raw.as_object() else {
                    return Err(LlmAdapterError::InvalidProviderRequest {
                        message: format!(
                            "Chat Completions reasoning entry {} must be a JSON object",
                            entry.entry_id
                        ),
                    });
                };
                let can_fold = messages
                    .last()
                    .is_some_and(|message: &oai_c::CompletionMessage| message.role == "assistant")
                    && last_assistant_source
                        .as_ref()
                        .is_some_and(|source| same_assistant_turn(source, &entry.source));
                if can_fold {
                    messages
                        .last_mut()
                        .expect("assistant present")
                        .extra
                        .extend(state.clone());
                } else {
                    let mut message = assistant_shell(dialect);
                    message.extra.extend(state.clone());
                    messages.push(message);
                }
                last_assistant_source = Some(entry.source.clone());
            }
            ContextEntryKind::ReasoningState | ContextEntryKind::ProviderOpaque => {
                require_completions_provider_kind(entry)?;
                if entry.content.media_type.as_deref() != Some(MEDIA_TYPE_JSON) {
                    return Err(LlmAdapterError::InvalidProviderRequest {
                        message: format!(
                            "Chat Completions native entry {} must contain JSON",
                            entry.entry_id
                        ),
                    });
                }
                let raw = read_json(blobs, &entry.content.content_ref).await?;
                let message: oai_c::CompletionMessage =
                    serde_json::from_value(raw).map_err(|error| {
                        LlmAdapterError::InvalidProviderRequest {
                            message: format!(
                                "Chat Completions native entry {} is not a message: {error}",
                                entry.entry_id
                            ),
                        }
                    })?;
                last_assistant_source = (message.role == "assistant").then(|| entry.source.clone());
                messages.push(message);
            }
            _ => {
                reject_foreign_provider_kind(entry)?;
                let message = materialize_message(blobs, entry, media_route, &mut media).await?;
                let assistant = message.role == "assistant";
                push_message(&mut messages, message);
                last_assistant_source = assistant.then(|| entry.source.clone());
            }
        }
        positions.push((entry.entry_id, messages.len().saturating_sub(1)));
    }
    Ok((messages, positions))
}

// Reasoning and visible output have distinct provenance labels, but belong
// to the same native assistant message when their run and turn agree.
fn same_assistant_turn(left: &ContextEntrySource, right: &ContextEntrySource) -> bool {
    match (left, right) {
        (
            ContextEntrySource::AssistantOutput {
                run_id: left_run,
                turn_id: left_turn,
            }
            | ContextEntrySource::Reasoning {
                run_id: left_run,
                turn_id: left_turn,
            },
            ContextEntrySource::AssistantOutput {
                run_id: right_run,
                turn_id: right_turn,
            }
            | ContextEntrySource::Reasoning {
                run_id: right_run,
                turn_id: right_turn,
            },
        ) => left_run == right_run && left_turn == right_turn,
        _ => left == right,
    }
}

fn reject_foreign_provider_kind(entry: &ContextEntry) -> LlmAdapterResult<()> {
    let Some(kind) = entry.content.provider_kind.as_deref() else {
        return Ok(());
    };
    if (kind.starts_with("openai.") || kind.starts_with("anthropic."))
        && !kind.starts_with("openai.completions.")
    {
        return Err(LlmAdapterError::RequestKindMismatch {
            message: format!(
                "context entry {} has provider kind {kind:?}, expected openai.completions.*",
                entry.entry_id
            ),
        });
    }
    Ok(())
}

fn require_completions_provider_kind(entry: &ContextEntry) -> LlmAdapterResult<()> {
    if entry
        .content
        .provider_kind
        .as_deref()
        .is_some_and(|kind| kind.starts_with("openai.completions."))
    {
        Ok(())
    } else {
        Err(LlmAdapterError::RequestKindMismatch {
            message: format!(
                "context entry {} has provider kind {:?}, expected openai.completions.*",
                entry.entry_id, entry.content.provider_kind
            ),
        })
    }
}

fn push_message(
    messages: &mut Vec<oai_c::CompletionMessage>,
    mut message: oai_c::CompletionMessage,
) {
    if message.role == "user"
        && let Some(previous) = messages.last_mut()
        && previous.role == "user"
    {
        let mut parts = take_parts(previous.content.take());
        parts.extend(take_parts(message.content.take()));
        previous.content = Some(oai_c::CompletionMessageContent::Parts(parts));
        return;
    }
    messages.push(message);
}

fn take_parts(content: Option<oai_c::CompletionMessageContent>) -> Vec<oai_c::CompletionContent> {
    match content {
        Some(oai_c::CompletionMessageContent::Text(text)) => vec![text_part(text)],
        Some(oai_c::CompletionMessageContent::Parts(parts)) => parts,
        None => Vec::new(),
    }
}

async fn materialize_message(
    blobs: &dyn BlobStore,
    entry: &ContextEntry,
    media_route: MediaRoute<'_>,
    media: &mut crate::media::RequestMedia,
) -> LlmAdapterResult<oai_c::CompletionMessage> {
    match &entry.kind {
        ContextEntryKind::Message { role } => {
            let role = match role {
                ContextMessageRole::User => "user",
                ContextMessageRole::Assistant => "assistant",
            };
            if role == "assistant"
                && entry.content.provider_kind.as_deref()
                    == Some(OPENAI_COMPLETIONS_MESSAGE_PROVIDER_KIND)
                && entry.content.media_type.as_deref() == Some(MEDIA_TYPE_JSON)
            {
                let raw = read_json(blobs, &entry.content.content_ref).await?;
                let native: oai_c::CompletionMessage =
                    serde_json::from_value(raw).map_err(|error| {
                        LlmAdapterError::InvalidProviderRequest {
                            message: format!("invalid Chat Completions assistant content: {error}"),
                        }
                    })?;
                let text = native.text();
                let refusal = text
                    .is_empty()
                    .then(|| llm_clients::content::completion_refusal(&native))
                    .flatten();
                // Response annotations stay in CAS. Replay the established text/refusal
                // shape, with reasoning and calls folded from their semantic entries.
                return Ok(oai_c::CompletionMessage {
                    role: role.to_owned(),
                    content: Some(oai_c::CompletionMessageContent::Text(if text.is_empty() {
                        refusal.clone().unwrap_or_default()
                    } else {
                        text
                    })),
                    refusal,
                    ..Default::default()
                });
            }
            // Media the route does not take lowers as a note in its place,
            // whoever produced it. Media the current run brought never gets
            // here: the request is refused before it is lowered.
            let content = if media_route.treatment(entry) != MediaTreatment::Lower {
                oai_c::CompletionMessageContent::Text(media_route.omission_note(entry))
            } else if media.is_omitted(entry) {
                oai_c::CompletionMessageContent::Text(crate::media::omission_placeholder(entry))
            } else if let Some(mime) =
                crate::blob_io::image_media_type(entry.content.media_type.as_deref())
            {
                let image = media.image(blobs, entry, mime).await?;
                oai_c::CompletionMessageContent::Parts(vec![
                    text_part(image.announcement(entry)),
                    part_with_extra(
                        "image_url",
                        "image_url",
                        json!({
                            "url": format!("data:{};base64,{}", image.media_type, image.base64)
                        }),
                    ),
                ])
            } else if let Some(document) = crate::blob_io::document_entry(entry) {
                if document.is_pdf {
                    let data = media.pdf_base64(blobs, entry).await?;
                    oai_c::CompletionMessageContent::Parts(vec![
                        text_part(crate::blob_io::media_announcement(entry)),
                        part_with_extra(
                            "file",
                            "file",
                            json!({
                                "filename": document.name.unwrap_or_else(|| "document.pdf".to_owned()),
                                "file_data": format!("data:{};base64,{data}", document.mime),
                            }),
                        ),
                    ])
                } else {
                    let text = read_text(blobs, &entry.content.content_ref).await?;
                    let header = document
                        .name
                        .map(|name| format!("[document: {name}]"))
                        .unwrap_or_else(|| "[document]".to_owned());
                    oai_c::CompletionMessageContent::Text(format!("{header}\n\n{text}"))
                }
            } else {
                oai_c::CompletionMessageContent::Text(
                    crate::blob_io::read_text(blobs, &entry.content.content_ref).await?,
                )
            };
            Ok(oai_c::CompletionMessage {
                role: role.to_owned(),
                content: Some(content),
                ..Default::default()
            })
        }
        ContextEntryKind::Catalog { .. } => Ok(text_message(
            "user",
            crate::catalog_prompts::stored_catalog_text(blobs, entry, &entry.content.content_ref)
                .await?,
        )),
        ContextEntryKind::ToolResult { call_id, .. } => Ok(oai_c::CompletionMessage {
            role: "tool".to_owned(),
            content: Some(oai_c::CompletionMessageContent::Text(
                read_text(blobs, &entry.content.content_ref).await?,
            )),
            tool_call_id: Some(call_id.as_str().to_owned()),
            ..Default::default()
        }),
        ContextEntryKind::Instructions
        | ContextEntryKind::ToolCall { .. }
        | ContextEntryKind::ReasoningState
        | ContextEntryKind::ProviderOpaque
        | ContextEntryKind::McpApprovalResponse { .. } => {
            unreachable!("handled by materialize_messages")
        }
    }
}

fn text_message(role: &str, text: String) -> oai_c::CompletionMessage {
    oai_c::CompletionMessage {
        role: role.to_owned(),
        content: Some(oai_c::CompletionMessageContent::Text(text)),
        ..Default::default()
    }
}

fn assistant_shell(dialect: CompletionDialect) -> oai_c::CompletionMessage {
    if dialect == CompletionDialect::DeepSeek {
        oai_c::CompletionMessage {
            role: "assistant".to_owned(),
            content: Some(oai_c::CompletionMessageContent::Text(String::new())),
            ..Default::default()
        }
    } else {
        oai_c::CompletionMessage {
            role: "assistant".to_owned(),
            extra: BTreeMap::from([("content".to_owned(), Value::Null)]),
            ..Default::default()
        }
    }
}

fn text_part(text: String) -> oai_c::CompletionContent {
    oai_c::CompletionContent {
        r#type: "text".to_owned(),
        text: Some(text),
        ..Default::default()
    }
}

fn part_with_extra(kind: &str, key: &str, value: Value) -> oai_c::CompletionContent {
    let mut extra = BTreeMap::new();
    extra.insert(key.to_owned(), value);
    oai_c::CompletionContent {
        r#type: kind.to_owned(),
        extra,
        ..Default::default()
    }
}

async fn materialize_tools(
    inventory: &dyn McpInventoryResolver,
    catalog: &mut crate::tool_catalog::ToolCatalog,
) -> LlmAdapterResult<Option<Vec<oai_c::CompletionTool>>> {
    let mut materialized = Vec::new();
    let mut runtime_mcp_tool_count = 0usize;
    for tool in &catalog.tools {
        match &tool.kind {
            crate::tool_catalog::ResolvedToolKind::Function(function) => {
                let mut definition = oai_c::CompletionFunction {
                    name: tool.name.as_str().to_owned(),
                    description: function.description.clone(),
                    parameters: Some(function.input_schema.clone()),
                    strict: function.strict,
                    extra: Default::default(),
                };
                if let Some(options) = &function.provider_options {
                    let Some(options) = options.as_object() else {
                        return Err(LlmAdapterError::InvalidProviderRequest {
                            message: format!(
                                "provider options for tool {} must be a JSON object",
                                tool.name
                            ),
                        });
                    };
                    definition.extra.extend(options.clone());
                }
                materialized.push(oai_c::CompletionTool {
                    r#type: oai_c::CompletionToolType::Function,
                    function: definition,
                });
            }
            crate::tool_catalog::ResolvedToolKind::RemoteMcp(spec)
                if spec.execution == RemoteMcpExecution::Runtime
                    && spec.exposure == RemoteMcpExposure::Search => {}
            crate::tool_catalog::ResolvedToolKind::RemoteMcp(spec)
                if spec.execution == RemoteMcpExecution::Runtime
                    && spec.exposure == RemoteMcpExposure::Inject =>
            {
                let runtime_tools = injected_runtime_tools(
                    inventory,
                    spec,
                    &tool.name,
                    &mut runtime_mcp_tool_count,
                )
                .await?;
                for (name, runtime_tool) in runtime_tools {
                    catalog.names.insert(
                        ToolName::new(name.clone()),
                        Some(runtime_tool.target(&tool.id, spec)),
                    )?;
                    let description =
                        catalog.runtime_mcp_description(&tool.id, &name, &runtime_tool);
                    materialized.push(oai_c::CompletionTool {
                        r#type: oai_c::CompletionToolType::Function,
                        function: oai_c::CompletionFunction {
                            name,
                            description,
                            parameters: Some(runtime_tool.input_schema),
                            // MCP accepts general JSON Schema. OpenAI strict
                            // functions accept only a narrower subset.
                            strict: Some(false),
                            extra: Default::default(),
                        },
                    });
                }
            }
            crate::tool_catalog::ResolvedToolKind::ProviderNative(_)
            | crate::tool_catalog::ResolvedToolKind::RemoteMcp(_) => {
                return Err(LlmAdapterError::InvalidProviderRequest {
                    message: format!(
                        "tool {} is not expressible by openai:completions",
                        tool.name
                    ),
                });
            }
        }
    }
    Ok((!materialized.is_empty()).then_some(materialized))
}

fn validate_dialect_capabilities(
    request: &LlmRequest,
    params: &crate::params::OpenAiCompletionsParams,
    dialect: CompletionDialect,
) -> LlmAdapterResult<()> {
    if dialect == CompletionDialect::OpenAi
        && params.stop.is_some()
        && is_openai_reasoning_model(&request.model.model)
    {
        return Err(LlmAdapterError::InvalidProviderRequest {
            message: format!(
                "OpenAI model {} does not support the stop parameter",
                request.model.model
            ),
        });
    }
    if dialect != CompletionDialect::DeepSeek {
        return Ok(());
    }

    if params
        .response_format
        .as_ref()
        .and_then(|format| format.get("type"))
        .and_then(Value::as_str)
        .is_some_and(|kind| kind != "json_object")
    {
        return Err(LlmAdapterError::InvalidProviderRequest {
            message: "DeepSeek Chat Completions supports response_format type json_object only"
                .to_owned(),
        });
    }
    if params.store.is_some() || !params.metadata.is_empty() {
        return Err(LlmAdapterError::InvalidProviderRequest {
            message:
                "DeepSeek Chat Completions does not support OpenAI store or metadata parameters"
                    .to_owned(),
        });
    }
    if request.tools.iter().any(
        |tool| matches!(&tool.kind, ToolKind::Function(function) if function.strict == Some(true)),
    ) {
        return Err(LlmAdapterError::InvalidProviderRequest {
            message: "DeepSeek strict function schemas require its beta API and are not portable through the standard completions dialect"
                .to_owned(),
        });
    }
    Ok(())
}

fn materialize_reasoning_effort(
    effort: Option<&str>,
    dialect: CompletionDialect,
    extra: &mut BTreeMap<String, Value>,
) -> LlmAdapterResult<Option<String>> {
    let Some(effort) = effort else {
        return Ok(None);
    };
    validate_openai_reasoning_effort(effort)?;
    match dialect {
        CompletionDialect::DeepSeek => {
            if effort == "minimal" {
                return Err(LlmAdapterError::InvalidProviderRequest {
                    message: "DeepSeek reasoning effort does not support minimal".to_owned(),
                });
            }
            let thinking = if effort == "none" {
                "disabled"
            } else {
                "enabled"
            };
            match extra.get("thinking") {
                Some(existing) if existing != &json!({"type":thinking}) => {
                    return Err(LlmAdapterError::InvalidProviderRequest {
                        message: "DeepSeek thinking provider param conflicts with reasoning_effort"
                            .to_owned(),
                    });
                }
                Some(_) => {}
                None => {
                    extra.insert("thinking".to_owned(), json!({"type":thinking}));
                }
            }
            Ok((effort != "none").then(|| effort.to_owned()))
        }
        // Which efforts a model takes is the model catalog's to say, checked
        // when the session or run is admitted; the adapter sends any effort
        // of its vocabulary.
        _ => Ok(Some(effort.to_owned())),
    }
}

fn is_openai_reasoning_model(model: &str) -> bool {
    let model = model.to_ascii_lowercase();
    model.starts_with("gpt-6")
        || model.starts_with("gpt-5")
        || model.starts_with("o1")
        || model.starts_with("o3")
        || model.starts_with("o4")
}

fn openai_tool_choice(choice: &LoweredToolChoice) -> oai_c::CompletionToolChoice {
    match choice {
        LoweredToolChoice::Auto => {
            oai_c::CompletionToolChoice::Mode(oai_c::CompletionToolChoiceMode::Auto)
        }
        LoweredToolChoice::None => {
            oai_c::CompletionToolChoice::Mode(oai_c::CompletionToolChoiceMode::None)
        }
        LoweredToolChoice::RequiredAny => {
            oai_c::CompletionToolChoice::Mode(oai_c::CompletionToolChoiceMode::Required)
        }
        LoweredToolChoice::Specific {
            wire_name: tool_name,
        } => oai_c::CompletionToolChoice::Function {
            r#type: oai_c::CompletionToolType::Function,
            function: oai_c::CompletionToolChoiceFunction {
                name: tool_name.as_str().to_owned(),
            },
        },
    }
}

fn materialize_tool_choice(
    choice: Option<&LoweredToolChoice>,
    dialect: CompletionDialect,
    extra: &BTreeMap<String, Value>,
) -> LlmAdapterResult<Option<oai_c::CompletionToolChoice>> {
    if dialect == CompletionDialect::DeepSeek && deepseek_thinking_enabled(extra) {
        return match choice {
            None | Some(LoweredToolChoice::Auto) => Ok(None),
            Some(_) => Err(LlmAdapterError::InvalidProviderRequest {
                message: "DeepSeek thinking mode does not accept the tool_choice parameter; use auto or disable thinking"
                    .to_owned(),
            }),
        };
    }
    Ok(choice.map(openai_tool_choice))
}

fn deepseek_thinking_enabled(extra: &BTreeMap<String, Value>) -> bool {
    extra
        .get("thinking")
        .and_then(|thinking| thinking.get("type"))
        .and_then(Value::as_str)
        != Some("disabled")
}

pub async fn result_from_response(
    blobs: &dyn BlobStore,
    request: &LlmGenerationRequest,
    response: &ApiResponse<oai_c::Completion>,
) -> LlmAdapterResult<LlmGenerationResult> {
    let choice = response.parsed.choices.first().ok_or_else(|| {
        LlmAdapterError::InvalidProviderResponse {
            message: format!("Chat completion {} has no choices", response.parsed.id),
        }
    })?;
    let message =
        choice
            .message
            .as_ref()
            .ok_or_else(|| LlmAdapterError::InvalidProviderResponse {
                message: format!("Chat completion {} has no message", response.parsed.id),
            })?;

    // Reasoning and calls retain their semantic entries. Keep the remaining
    // native message fields together, including unknown response metadata.
    let mut payload = raw_assistant_message(&response.raw_json)
        .cloned()
        .ok_or_else(|| LlmAdapterError::InvalidProviderResponse {
            message: "Chat Completions response has no raw assistant message".to_owned(),
        })?;
    let reasoning_state = ["reasoning_content", "reasoning", "reasoning_details"]
        .into_iter()
        .filter_map(|key| payload.remove(key).map(|value| (key.to_owned(), value)))
        .collect::<serde_json::Map<_, _>>();
    payload.remove("tool_calls");
    let mut context_entries = Vec::new();
    let mut tool_calls = Vec::new();
    let text = message.text();
    let refusal = llm_clients::content::completion_refusal(message);
    let visible = if text.is_empty() {
        refusal.as_deref().unwrap_or("")
    } else {
        &text
    };
    if !visible.is_empty()
        || payload
            .get("annotations")
            .is_some_and(|value| !value.is_null())
    {
        let content_ref = put_json(blobs, &payload).await?;
        context_entries.push(ContextEntryInput {
            kind: ContextEntryKind::Message {
                role: ContextMessageRole::Assistant,
            },
            content: harness::ContentRef {
                content_ref,
                media_type: Some(MEDIA_TYPE_JSON.to_owned()),
                provider_kind: Some(OPENAI_COMPLETIONS_MESSAGE_PROVIDER_KIND.to_owned()),
            },
            preview: Some(visible.chars().take(256).collect()),
            origin: None,
            provenance_ref: None,
            token_estimate: None,
        });
    }

    if !reasoning_state.is_empty() {
        let reasoning_state = Value::Object(reasoning_state);
        let preview = llm_clients::content::openai_completion_reasoning(&reasoning_state)
            .filter(|text| !text.is_empty())
            .map(|text| text.chars().take(256).collect());
        let content_ref = put_json(blobs, &reasoning_state).await?;
        context_entries.push(ContextEntryInput {
            kind: ContextEntryKind::ReasoningState,
            content: harness::ContentRef {
                content_ref,
                media_type: Some(MEDIA_TYPE_JSON.to_owned()),
                provider_kind: Some(OPENAI_COMPLETIONS_REASONING_PROVIDER_KIND.to_owned()),
            },
            preview,
            origin: None,
            provenance_ref: None,
            token_estimate: None,
        });
    }

    for (index, call) in message.tool_calls.iter().flatten().enumerate() {
        let raw_call = raw_tool_call(&response.raw_json, index, call)?;
        let (entry, observed) = tool_call_context(blobs, call, raw_call).await?;
        context_entries.push(entry);
        tool_calls.push(observed);
    }

    let usage = response.parsed.usage.as_ref().map(llm_usage);
    let context_token_estimate = response
        .parsed
        .usage
        .as_ref()
        .and_then(|usage| usage.prompt_tokens)
        .map(|tokens| TokenEstimate {
            tokens: u64_to_u32(tokens),
            quality: TokenEstimateQuality::ProviderCounted,
        });
    let finish = finish_reason(choice.finish_reason.as_deref(), !tool_calls.is_empty());
    let (status, failure_ref, context_entries, tool_calls) = if finish == LlmFinish::ContentFilter {
        // Same treatment as a provider refusal: the turn fails with the
        // reason (and the model's refusal text when it sent one), partial
        // content is dropped, and nothing falls back to another model.
        let detail = refusal
            .as_deref()
            .map(|refusal| format!(": {refusal}"))
            .unwrap_or_default();
        let failure_ref = put_text(
            blobs,
            format!(
                "core agent LLM generation failed\nrun_id={}\nturn_id={}\n\
                 error=Chat completion {} stopped for content_filter{detail}\n",
                request.run_id, request.turn_id, response.parsed.id
            ),
        )
        .await?;
        (
            LlmGenerationStatus::Failed,
            Some(failure_ref),
            Vec::new(),
            Vec::new(),
        )
    } else if finish == LlmFinish::Length {
        // Cut off at the output cap: fail the turn but keep the partial
        // text; tool calls from an unfinished turn have no outputs to replay
        // against and are dropped with the reasoning state.
        let failure_ref = put_text(
            blobs,
            truncation_failure_text(
                request.run_id,
                request.turn_id,
                "Chat completion",
                &response.parsed.id,
                request.request.output_limit.map(u64::from),
                usage.as_ref().and_then(|usage| usage.output_tokens),
                usage.as_ref().and_then(|usage| usage.reasoning_tokens),
            ),
        )
        .await?;
        (
            LlmGenerationStatus::Failed,
            Some(failure_ref),
            partial_output_entries(blobs, context_entries).await?,
            Vec::new(),
        )
    } else {
        (
            LlmGenerationStatus::Succeeded,
            None,
            context_entries,
            tool_calls,
        )
    };
    Ok(LlmGenerationResult {
        run_id: request.run_id,
        turn_id: request.turn_id,
        status,
        failure_ref,
        rejected_entry_ids: Vec::new(),
        context_entries,
        facts: LlmGenerationFacts {
            duration_ms: None,
            provider_response_id: Some(response.parsed.id.clone()),
            finish,
            usage,
            tool_calls,
            approval_requests: Vec::new(),
            context_token_estimate,
        },
    })
}

pub async fn result_from_compact_response(
    blobs: &dyn BlobStore,
    request: &ContextCompactionRequest,
    response: &ApiResponse<oai_c::Completion>,
) -> LlmAdapterResult<ContextCompactionResult> {
    reject_failure_finish(response)?;
    if response.parsed.choices.iter().any(|choice| {
        finish_reason(choice.finish_reason.as_deref(), false) == LlmFinish::ContextLimit
    }) {
        return Err(LlmAdapterError::ContextLimit {
            message: "compaction input exceeds the model context window".into(),
        });
    }
    if response.parsed.choices.len() != 1
        || response.parsed.choices[0].finish_reason.as_deref() != Some("stop")
    {
        return Err(LlmAdapterError::InvalidProviderResponse {
            message: "Chat Completions compaction did not finish with a complete summary".into(),
        });
    }
    let summary = response.parsed.output_text();
    let summary = summary.trim();
    if summary.is_empty() {
        return Err(LlmAdapterError::InvalidProviderResponse {
            message: format!(
                "Chat Completions compaction response {} did not include summary text",
                response.parsed.id
            ),
        });
    }
    let content_ref = put_text(blobs, summary).await?;
    Ok(ContextCompactionResult {
        usage: response.parsed.usage.as_ref().map(llm_usage),
        calls: 1,
        session_id: request.session_id.clone(),
        context_revision: request.request.context.context_revision,
        status: ContextCompactionStatus::Succeeded,
        failure_ref: None,
        context_entries: vec![ContextEntryInput {
            kind: ContextEntryKind::Message {
                role: ContextMessageRole::User,
            },
            content: harness::ContentRef {
                content_ref,
                media_type: Some(MEDIA_TYPE_TEXT.to_owned()),
                provider_kind: Some(OPENAI_COMPLETIONS_COMPACTION_PROVIDER_KIND.to_owned()),
            },
            preview: Some(summary.chars().take(256).collect()),
            origin: None,
            provenance_ref: None,
            token_estimate: None,
        }],
    })
}

fn raw_tool_call(
    raw_response: &Value,
    index: usize,
    call: &oai_c::CompletionToolCall,
) -> LlmAdapterResult<Value> {
    if let Some(raw) = raw_response
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|choices| choices.first())
        .and_then(|choice| choice.get("message"))
        .and_then(|message| message.get("tool_calls"))
        .and_then(Value::as_array)
        .and_then(|calls| calls.get(index))
    {
        return Ok(raw.clone());
    }
    serde_json::to_value(call).map_err(|error| LlmAdapterError::InvalidProviderResponse {
        message: format!("failed to encode Chat Completions tool call: {error}"),
    })
}

fn raw_assistant_message(raw_response: &Value) -> Option<&serde_json::Map<String, Value>> {
    raw_response
        .get("choices")?
        .as_array()?
        .first()?
        .get("message")?
        .as_object()
}

/// Some compatible APIs encode provider failures as a successful HTTP
/// response with a failure finish reason. Turn those into typed provider
/// errors so the normal bounded retry path handles them instead of committing
/// a successful generation with `Unknown` finish.
fn reject_failure_finish(response: &ApiResponse<oai_c::Completion>) -> LlmAdapterResult<()> {
    let Some(choice) = response.parsed.choices.first() else {
        return Ok(());
    };
    let Some(reason @ ("insufficient_system_resource" | "error")) = choice.finish_reason.as_deref()
    else {
        return Ok(());
    };
    let details = choice
        .extra
        .get("error")
        .or_else(|| response.parsed.extra.get("error"));
    let message = details
        .and_then(|value| value.get("message"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| format!("provider returned completion finish_reason {reason}"));
    let error = llm_clients::ProviderHttpError {
        api_kind: oai_c::API_KIND.to_owned(),
        status: 503,
        kind: llm_clients::ProviderFailureKind::Server,
        message,
        error_code: Some(reason.to_owned()),
        error_type: Some("completion_finish_reason".to_owned()),
        retryable: true,
        retry_after: response.headers.retry_after(),
        raw_json: Some(response.raw_json.clone()),
        raw_text: None,
        headers: response.headers.clone(),
    };
    Err(llm_clients::LlmApiError::from(error).into())
}

async fn tool_call_context(
    blobs: &dyn BlobStore,
    call: &oai_c::CompletionToolCall,
    raw_call: Value,
) -> LlmAdapterResult<(ContextEntryInput, ObservedToolCall)> {
    let id = call
        .id
        .as_deref()
        .ok_or_else(|| LlmAdapterError::InvalidProviderResponse {
            message: "Chat Completions tool call is missing id".to_owned(),
        })?;
    let call_id = ToolCallId::try_new(id.to_owned()).map_err(|error| {
        LlmAdapterError::InvalidProviderResponse {
            message: format!("invalid Chat Completions tool call id {id:?}: {error}"),
        }
    })?;
    let function =
        call.function
            .as_ref()
            .ok_or_else(|| LlmAdapterError::InvalidProviderResponse {
                message: format!("Chat Completions tool call {id} has no function"),
            })?;
    let name =
        function
            .name
            .as_deref()
            .ok_or_else(|| LlmAdapterError::InvalidProviderResponse {
                message: format!("Chat Completions tool call {id} has no function name"),
            })?;
    let tool_name = ToolName::try_new(name.to_owned()).map_err(|error| {
        LlmAdapterError::InvalidProviderResponse {
            message: format!("invalid Chat Completions tool name {name:?}: {error}"),
        }
    })?;
    let raw_arguments = crate::tool_arguments::observed(function.arguments.as_deref());
    let arguments_ref = match serde_json::from_str::<Value>(raw_arguments) {
        Ok(arguments) => put_json(blobs, &arguments).await?,
        // Kept as the model sent them: the runtime refuses the call before any
        // tool runs and quotes them back, so the model can correct itself.
        Err(_) => crate::blob_io::put_bytes(blobs, raw_arguments.as_bytes().to_vec()).await?,
    };
    let native_call_ref = put_json(blobs, &raw_call).await?;
    Ok((
        ContextEntryInput {
            kind: ContextEntryKind::ToolCall {
                call_id: call_id.clone(),
                name: tool_name.clone(),
            },
            content: harness::ContentRef {
                content_ref: native_call_ref.clone(),
                media_type: Some(MEDIA_TYPE_JSON.to_owned()),
                provider_kind: Some(OPENAI_COMPLETIONS_TOOL_CALL_PROVIDER_KIND.to_owned()),
            },
            preview: None,
            origin: None,
            provenance_ref: None,
            token_estimate: None,
        },
        ObservedToolCall {
            call_id,
            target: None,
            tool_name,
            provider_kind: Some(OPENAI_COMPLETIONS_TOOL_CALL_PROVIDER_KIND.to_owned()),
            arguments_ref,
            native_call_ref: Some(native_call_ref),
        },
    ))
}

fn finish_reason(reason: Option<&str>, has_tool_calls: bool) -> LlmFinish {
    match reason {
        Some("tool_calls" | "function_call") => LlmFinish::ToolCalls,
        Some("stop") => LlmFinish::Stop,
        Some("length") => LlmFinish::Length,
        Some("content_filter") => LlmFinish::ContentFilter,
        Some("context_length_exceeded" | "max_input_tokens" | "max_prompt_tokens") => {
            LlmFinish::ContextLimit
        }
        Some(_) => LlmFinish::Unknown,
        None if has_tool_calls => LlmFinish::ToolCalls,
        None => LlmFinish::Unknown,
    }
}

fn llm_usage(usage: &oai_c::CompletionUsage) -> LlmUsage {
    LlmUsage {
        input_tokens: usage.prompt_tokens.map(u64_to_u32),
        output_tokens: usage.completion_tokens.map(u64_to_u32),
        reasoning_tokens: usage.reasoning_tokens().map(u64_to_u32),
        total_tokens: usage.total_tokens.map(u64_to_u32),
        cached_input_tokens: usage.cached_tokens().map(u64_to_u32),
        cache_write_input_tokens: None,
        cache_miss_input_tokens: usage.cache_miss_tokens().map(u64_to_u32),
    }
}

fn optional_f64(value: Option<&Value>, name: &'static str) -> LlmAdapterResult<Option<f64>> {
    value
        .map(|value| {
            value
                .as_f64()
                .ok_or_else(|| LlmAdapterError::InvalidProviderRequest {
                    message: format!("{name} must be a JSON number"),
                })
        })
        .transpose()
}

fn non_empty_map<K, V>(map: BTreeMap<K, V>) -> Option<BTreeMap<K, V>> {
    (!map.is_empty()).then_some(map)
}

fn u64_to_u32(value: u64) -> u32 {
    value.min(u64::from(u32::MAX)) as u32
}

#[cfg(test)]
mod tests {
    use harness::ToolSpec;
    use harness::{ToolChoice, ToolId};
    use std::sync::{Arc, Mutex};

    use harness::{
        BlobRef, ContextEntryId, ContextSnapshot, FunctionToolSpec, ModelSelection, ProviderParams,
        RunId, SessionId, ToolParallelism, TurnId,
        storage::{BlobStore, InMemoryBlobStore},
    };
    use llm_clients::HeaderSnapshot;
    use serde_json::json;

    use super::*;

    struct StaticMcpInventory;

    #[async_trait]
    impl McpInventoryResolver for StaticMcpInventory {
        async fn list_tools(
            &self,
            _spec: &harness::RemoteMcpToolSpec,
        ) -> Result<Vec<crate::RuntimeMcpTool>, crate::McpInventoryError> {
            Ok(vec![crate::RuntimeMcpTool {
                remote_name: "lookup".to_owned(),
                description: Some("Lookup".to_owned()),
                input_schema: json!({"type": "object"}),
                output_schema: Some(
                    json!({"type":"object","properties":{"found":{"type":"boolean"}},"required":["found"]}),
                ),
                annotations: None,
            }])
        }

        async fn list_tools_with_status(
            &self,
            spec: &harness::RemoteMcpToolSpec,
        ) -> Result<crate::mcp::McpListing, crate::McpInventoryError> {
            if spec.server_id == "offline" {
                return Ok(crate::mcp::McpListing {
                    tools: vec![],
                    warning: Some("tools/list failed: HTTP 401 (unauthorized)"),
                });
            }
            Ok(crate::mcp::McpListing {
                tools: self.list_tools(spec).await?,
                warning: None,
            })
        }

        async fn server_url(&self, _: &str) -> Result<Option<String>, crate::McpInventoryError> {
            Ok(None)
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn code_mode_describes_injected_mcp_structured_content_without_changing_inputs() {
        let blobs = InMemoryBlobStore::new();
        let mut request = request(Vec::new());
        request.tools = vec![ToolSpec {
            id: ToolId::new("mcp_schema"),
            kind: ToolKind::RemoteMcp(harness::RemoteMcpToolSpec {
                environment: None,
                server_id: "schema".into(),
                record_revision: 1,
                server_label: "schema".into(),
                description_ref: None,
                allowed_tools: None,
                execution: RemoteMcpExecution::Runtime,
                exposure: RemoteMcpExposure::Inject,
                approval: harness::RemoteMcpApprovalPolicy::Never,
                defer_loading: None,
            }),
            execution: Default::default(),
            parallelism: ToolParallelism::ParallelSafe,
        }];
        let ordinary = serde_json::to_value(
            materialize_create_request_with_inventory(&blobs, &StaticMcpInventory, &request)
                .await
                .unwrap(),
        )
        .unwrap();
        for allowed in [true, false] {
            request.code_mode = Some(harness::CodeModePresentation {
                allowed_tools: if allowed {
                    [ToolId::new("mcp_schema")].into_iter().collect()
                } else {
                    Default::default()
                },
                workflow_results: Default::default(),
            });
            let wire = serde_json::to_value(
                materialize_create_request_with_inventory(&blobs, &StaticMcpInventory, &request)
                    .await
                    .unwrap(),
            )
            .unwrap();
            let function = &wire["tools"][0]["function"];
            let description = function["description"].as_str().unwrap();
            assert_eq!(function["name"], "mcp_schema__lookup");
            assert!(description.contains("only result.structuredContent"));
            assert!(description.contains("error.value"));
            assert_eq!(
                description.contains("await tools[\"mcp_schema__lookup\"](args)"),
                allowed
            );
            let schema: serde_json::Value = serde_json::from_str(
                description
                    .split_once("MCP structuredContent JSON Schema: ")
                    .unwrap()
                    .1,
            )
            .unwrap();
            assert_eq!(schema["properties"]["found"]["type"], "boolean");
            let mut restored = wire.clone();
            let before = &ordinary["tools"][0]["function"];
            restored["tools"][0]["function"]["description"] = before["description"].clone();
            assert_eq!(restored, ordinary);
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn runtime_mcp_is_available_on_openai_compatible_completions() {
        let blobs = InMemoryBlobStore::new();
        let tools = materialize_tools(
            &StaticMcpInventory,
            &mut crate::tool_catalog::ToolCatalog::resolve(
                &blobs,
                &tools::runtime::ToolTarget::api_kind(ProviderApiKind::OpenAiCompletions),
                &[ToolSpec {
                    id: ToolId::try_new("mcp_internal").expect("name"),
                    kind: ToolKind::RemoteMcp(harness::RemoteMcpToolSpec {
                        environment: None,
                        server_id: "internal".to_owned(),
                        record_revision: 2,
                        server_label: "internal".to_owned(),
                        description_ref: None,
                        allowed_tools: None,
                        execution: RemoteMcpExecution::Runtime,
                        exposure: RemoteMcpExposure::Inject,
                        approval: harness::RemoteMcpApprovalPolicy::Never,
                        defer_loading: None,
                    }),
                    execution: Default::default(),
                    parallelism: ToolParallelism::ParallelSafe,
                }],
            )
            .await
            .expect("catalog"),
        )
        .await
        .expect("materialize runtime MCP");
        let value = serde_json::to_value(tools).expect("tools json");
        assert_eq!(value[0]["function"]["name"], "mcp_internal__lookup");
        assert_eq!(value[0]["function"]["strict"], false);
    }

    struct FakeOpenAiCompletionsApi {
        response: ApiResponse<oai_c::Completion>,
        seen_auth: Mutex<Vec<Option<String>>>,
        seen_endpoint: Mutex<Vec<bool>>,
    }

    #[async_trait]
    impl OpenAiCompletionsApi for FakeOpenAiCompletionsApi {
        async fn create(
            &self,
            _request: oai_c::CreateCompletionRequest,
            auth: Option<llm_clients::RequestAuth<'_>>,
            endpoint: Option<&llm_clients::EndpointOverride>,
        ) -> Result<ApiResponse<oai_c::Completion>, llm_clients::LlmApiError> {
            self.seen_auth
                .lock()
                .expect("lock")
                .push(auth.map(|auth| match auth {
                    llm_clients::RequestAuth::None => "none".to_owned(),
                    llm_clients::RequestAuth::ApiKey(value) => format!("api_key:{value}"),
                    llm_clients::RequestAuth::Bearer(value) => format!("bearer:{value}"),
                    llm_clients::RequestAuth::ScopedBearer(_) => "scoped bearer".to_owned(),
                }));
            self.seen_endpoint
                .lock()
                .expect("lock")
                .push(endpoint.is_some());
            Ok(self.response.clone())
        }
    }

    fn fake_api() -> Arc<FakeOpenAiCompletionsApi> {
        let raw = json!({
            "id": "chatcmpl_fake",
            "choices": [{
                "index": 0,
                "finish_reason": "stop",
                "message": { "role": "assistant", "content": "done" }
            }]
        });
        Arc::new(FakeOpenAiCompletionsApi {
            response: ApiResponse {
                parsed: serde_json::from_value(raw.clone()).expect("response"),
                raw_json: raw,
                status: 200,
                headers: HeaderSnapshot::default(),
            },
            seen_auth: Mutex::new(Vec::new()),
            seen_endpoint: Mutex::new(Vec::new()),
        })
    }

    fn model() -> ModelSelection {
        ModelSelection {
            api_kind: ProviderApiKind::OpenAiCompletions,
            provider_id: "openai".to_owned(),
            model: "gpt-6.1-terra".to_owned(),
        }
    }

    fn model_for(provider_id: &str, model: &str) -> ModelSelection {
        ModelSelection {
            api_kind: ProviderApiKind::OpenAiCompletions,
            provider_id: provider_id.to_owned(),
            model: model.to_owned(),
        }
    }

    fn request(entries: Vec<ContextEntry>) -> LlmRequest {
        LlmRequest {
            code_mode: None,
            model: model(),
            request_fingerprint: "sha256:test".to_owned(),
            context: ContextSnapshot {
                api_kind: ProviderApiKind::OpenAiCompletions,
                context_revision: 7,
                entries,
                token_estimate: None,
            },
            tools: Vec::new(),
            tool_choice: None,
            output_limit: None,
            reasoning_effort: None,
            parallel_tool_use: None,
            processing_tier: None,
            compaction: None,
            params: None,
            input_types: None,
        }
    }

    fn entry(
        id: u64,
        kind: ContextEntryKind,
        source: ContextEntrySource,
        content_ref: BlobRef,
    ) -> ContextEntry {
        ContextEntry {
            entry_id: ContextEntryId::new(id),
            key: None,
            kind,
            source,
            content: harness::ContentRef {
                content_ref,
                media_type: Some(MEDIA_TYPE_TEXT.to_owned()),
                provider_kind: None,
            },
            preview: None,
            origin: None,
            provenance_ref: None,
            token_estimate: None,
            supersedes: None,
        }
    }

    /// The media route of `dialect` for a request that belongs to no run.
    fn no_run_route(dialect: CompletionDialect) -> MediaRoute<'static> {
        match dialect.media_route(&model(), None) {
            MediaRoute::Native => MediaRoute::Native,
            MediaRoute::Limited {
                accepts,
                current_run,
                ..
            } => MediaRoute::Limited {
                model: "test-model",
                accepts,
                current_run,
            },
            MediaRoute::Withholding { .. } => unreachable!("a dialect's default sends all media"),
        }
    }

    fn generation_request(request: LlmRequest) -> LlmGenerationRequest {
        LlmGenerationRequest {
            session_id: SessionId::try_new("session_test").expect("session id"),
            run_id: RunId::new(2),
            turn_id: TurnId::new(3),
            request,
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn runtime_listing_failure_is_visible_once_and_recovery_updates_the_session() {
        let blobs = Arc::new(InMemoryBlobStore::new());
        let adapter = OpenAiCompletionsLlmAdapter::new(fake_api(), blobs.clone())
            .with_mcp_inventory_resolver(Arc::new(StaticMcpInventory))
            .with_debug_dumps(true);
        let mut generation = generation_request(request(Vec::new()));
        for id in ["offline", "healthy"] {
            generation.request.tools.push(ToolSpec {
                id: ToolId::new(format!("mcp_{id}")),
                kind: ToolKind::RemoteMcp(harness::RemoteMcpToolSpec {
                    environment: None,
                    server_id: id.into(),
                    record_revision: 1,
                    server_label: id.into(),
                    description_ref: None,
                    allowed_tools: None,
                    execution: RemoteMcpExecution::Runtime,
                    exposure: RemoteMcpExposure::Inject,
                    approval: harness::RemoteMcpApprovalPolicy::Never,
                    defer_loading: None,
                }),
                execution: Default::default(),
                parallelism: ToolParallelism::ParallelSafe,
            });
        }
        let first = adapter.generate(generation.clone()).await.unwrap();
        let wire = crate::blob_io::read_json(
            blobs.as_ref(),
            &first.debug_dumps.unwrap().provider_request_ref,
        )
        .await
        .unwrap();
        assert_eq!(wire["tools"].as_array().unwrap().len(), 1);
        assert_eq!(wire["tools"][0]["function"]["name"], "mcp_healthy__lookup");
        let notice = &first.result.context_entries[0];
        let reason = "offline: tools/list failed: HTTP 401";
        assert!(wire["messages"].to_string().contains(reason));
        assert!(
            crate::blob_io::read_text(blobs.as_ref(), &notice.content.content_ref)
                .await
                .unwrap()
                .contains(reason)
        );

        // Replay the notice exactly as the reducer would place it in context.
        let mut prior = entry(
            1,
            notice.kind.clone(),
            ContextEntrySource::AssistantOutput {
                run_id: generation.run_id,
                turn_id: generation.turn_id,
            },
            notice.content.content_ref.clone(),
        );
        prior.origin = notice.origin.clone();
        generation.request.context.entries.push(prior);
        let repeat = adapter.generate(generation.clone()).await.unwrap();
        assert!(
            repeat
                .result
                .context_entries
                .iter()
                .all(|e| !matches!(e.kind, ContextEntryKind::Catalog { .. }))
        );
        generation.request.tools.remove(0);
        let cleared = adapter.generate(generation).await.unwrap();
        let recovery = &cleared.result.context_entries[0];
        assert!(matches!(recovery.kind, ContextEntryKind::Catalog { .. }));
        assert!(
            crate::blob_io::read_text(blobs.as_ref(), &recovery.content.content_ref)
                .await
                .unwrap()
                .contains("no credential or tool-list failures")
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn generate_passes_stored_api_key_to_client() {
        let blobs = Arc::new(InMemoryBlobStore::new());
        let api = fake_api();
        let adapter = OpenAiCompletionsLlmAdapter::new(api.clone(), blobs)
            .with_provider_key_resolver(Arc::new(
                crate::provider_keys::StaticModelProviders::new().with_key("openai", "stored-key"),
            ));

        adapter
            .generate(generation_request(request(Vec::new())))
            .await
            .expect("generate");

        assert_eq!(
            api.seen_auth.lock().expect("lock").as_slice(),
            [Some("api_key:stored-key".to_owned())]
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn generate_passes_stored_oauth_bearer_to_client() {
        let blobs = Arc::new(InMemoryBlobStore::new());
        let api = fake_api();
        let adapter = OpenAiCompletionsLlmAdapter::new(api.clone(), blobs)
            .with_provider_key_resolver(Arc::new(
                crate::provider_keys::StaticModelProviders::new()
                    .with_bearer("openai", "oauth-token"),
            ));

        adapter
            .generate(generation_request(request(Vec::new())))
            .await
            .expect("generate");

        assert_eq!(
            api.seen_auth.lock().expect("lock").as_slice(),
            [Some("bearer:oauth-token".to_owned())]
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn generate_without_a_resolver_uses_the_client_key() {
        let blobs = Arc::new(InMemoryBlobStore::new());
        let api = fake_api();
        let adapter = OpenAiCompletionsLlmAdapter::new(api.clone(), blobs);

        adapter
            .generate(generation_request(request(Vec::new())))
            .await
            .expect("generate");

        assert_eq!(api.seen_auth.lock().expect("lock").as_slice(), [None]);
        assert_eq!(api.seen_endpoint.lock().expect("lock").as_slice(), [false]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn generate_fails_before_provider_io_when_the_provider_is_not_configured() {
        let blobs = Arc::new(InMemoryBlobStore::new());
        let api = fake_api();
        let adapter = OpenAiCompletionsLlmAdapter::new(api.clone(), blobs)
            .with_provider_key_resolver(
                Arc::new(crate::provider_keys::StaticModelProviders::new()),
            );

        let error = adapter
            .generate(generation_request(request(Vec::new())))
            .await
            .expect_err("an undeclared provider must fail generation");

        assert!(matches!(
            error,
            LlmAdapterError::ProviderNotConfigured { .. }
        ));
        assert_eq!(
            error.to_string(),
            "model provider openai is not configured for this universe; add it under Models"
        );
        assert!(
            api.seen_auth.lock().expect("lock").is_empty(),
            "no provider call may happen without a provider record"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn custom_provider_passes_endpoint_and_explicit_anonymous_auth_to_client() {
        let blobs = Arc::new(InMemoryBlobStore::new());
        let api = fake_api();
        let endpoint = crate::provider_keys::ResolvedEndpoint::new(
            "http://127.0.0.1:8080/v1",
            &BTreeMap::new(),
            ["openai:completions".to_owned()],
        )
        .expect("endpoint");
        let resolver = crate::provider_keys::StaticModelProviders::new().with_provider(
            "ollama",
            crate::provider_keys::ResolvedModelProvider {
                auth: None,
                endpoint: Some(endpoint),
            },
        );
        let adapter = OpenAiCompletionsLlmAdapter::new(api.clone(), blobs)
            .with_provider_key_resolver(Arc::new(resolver));
        let mut request = request(Vec::new());
        request.model.provider_id = "ollama".to_owned();

        adapter
            .generate(generation_request(request))
            .await
            .expect("generate");

        assert_eq!(
            api.seen_auth.lock().expect("lock").as_slice(),
            [Some("none".to_owned())]
        );
        assert_eq!(api.seen_endpoint.lock().expect("lock").as_slice(), [true]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn materializes_developer_user_params_and_neutral_fields() {
        let blobs = InMemoryBlobStore::new();
        let instructions = blobs.insert_text("Be precise.").await;
        let user = blobs.insert_text("Hello").await;
        let mut request = request(vec![
            entry(
                1,
                ContextEntryKind::Instructions,
                ContextEntrySource::ContextEdit,
                instructions,
            ),
            entry(
                2,
                ContextEntryKind::Message {
                    role: ContextMessageRole::User,
                },
                ContextEntrySource::RunInput {
                    run_id: RunId::new(2),
                    input_index: 0,
                },
                user,
            ),
        ]);
        request.output_limit = Some(321);
        request.reasoning_effort = Some("max".to_owned());
        request.parallel_tool_use = Some(false);
        request.processing_tier = Some(harness::ModelProcessingTier::Fast);
        request.tool_choice = Some(ToolChoice::RequiredAny);
        request.params = Some(ProviderParams::new(
            ProviderApiKind::OpenAiCompletions,
            json!({
                "temperature": 0.25,
                "top_p": 0.9,
                "store": true,
                "metadata": { "suite": "unit" },
                "extra": { "extra_wire_field": "kept" }
            }),
        ));

        let materialized = materialize_create_request(&blobs, &request)
            .await
            .expect("materialize");
        let value = serde_json::to_value(materialized).expect("json");

        assert_eq!(
            value["messages"],
            json!([
                { "role": "developer", "content": "Be precise." },
                { "role": "user", "content": "Hello" }
            ])
        );
        assert_eq!(value["max_completion_tokens"], 321);
        assert_eq!(value["reasoning_effort"], "max");
        assert_eq!(value["parallel_tool_calls"], false);
        assert_eq!(value["tool_choice"], "required");
        assert_eq!(value["temperature"], 0.25);
        assert_eq!(value["service_tier"], "fast");
        assert_eq!(value["extra_wire_field"], "kept");
        assert_eq!(value["stream"], false);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn deepseek_uses_system_role_and_legacy_token_budget_for_generation_and_compaction() {
        let blobs = InMemoryBlobStore::new();
        let instructions = blobs.insert_text("Be precise.").await;
        let mut deepseek_request = request(vec![entry(
            1,
            ContextEntryKind::Instructions,
            ContextEntrySource::ContextEdit,
            instructions,
        )]);
        deepseek_request.model = model_for("deepseek", "deepseek-v4-pro");
        deepseek_request.output_limit = Some(321);
        deepseek_request.reasoning_effort = Some("max".to_owned());

        let materialized = materialize_create_request(&blobs, &deepseek_request)
            .await
            .expect("DeepSeek request");
        assert_eq!(materialized.messages[0].role, "system");
        assert_eq!(materialized.max_tokens, Some(321));
        assert_eq!(materialized.max_completion_tokens, None);
        assert_eq!(materialized.reasoning_effort.as_deref(), Some("max"));
        assert_eq!(materialized.extra["thinking"], json!({"type":"enabled"}));

        let task = ContextCompactionTask {
            covered_entry_ids: Vec::new(),
            tools: Vec::new(),
            input_limit_tokens: None,
            model: deepseek_request.model,
            request_fingerprint: "sha256:deepseek-compact".to_owned(),
            context: deepseek_request.context,
            target_tokens: Some(128),
            input_types: None,
        };
        let compact = materialize_compact_request(&blobs, &task)
            .await
            .expect("DeepSeek compact request");
        assert_eq!(compact.messages[0].role, "system");
        assert_eq!(compact.max_tokens, Some(128));
        assert_eq!(compact.max_completion_tokens, None);
        assert_eq!(compact.extra["thinking"], json!({"type":"disabled"}));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn deepseek_rejects_nonportable_schema_and_strict_features_before_io() {
        let blobs = InMemoryBlobStore::new();
        let mut schema_request = request(Vec::new());
        schema_request.model = model_for("deepseek", "deepseek-v4-flash");
        schema_request.params = Some(ProviderParams::new(
            ProviderApiKind::OpenAiCompletions,
            json!({"response_format":{"type":"json_schema","json_schema":{"name":"x"}}}),
        ));
        assert!(matches!(
            materialize_create_request(&blobs, &schema_request).await,
            Err(LlmAdapterError::InvalidProviderRequest { .. })
        ));

        let schema_ref = put_json(&blobs, &json!({"type":"object"}))
            .await
            .expect("schema");
        let mut strict_request = request(Vec::new());
        strict_request.model = model_for("deepseek", "deepseek-v4-flash");
        strict_request.tools.push(ToolSpec {
            id: ToolId::new("strict_tool"),
            kind: ToolKind::Function(FunctionToolSpec {
                description_ref: None,
                input_schema_ref: schema_ref,
                output_schema_ref: None,
                strict: Some(true),
                provider_options_ref: None,
            }),
            parallelism: ToolParallelism::Exclusive,
            execution: Default::default(),
        });
        assert!(matches!(
            materialize_create_request(&blobs, &strict_request).await,
            Err(LlmAdapterError::InvalidProviderRequest { .. })
        ));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn rejects_stop_for_openai_reasoning_models_before_io() {
        let blobs = InMemoryBlobStore::new();
        let mut stop_request = request(Vec::new());
        stop_request.params = Some(ProviderParams::new(
            ProviderApiKind::OpenAiCompletions,
            json!({"stop":"STOP"}),
        ));

        let error = materialize_create_request(&blobs, &stop_request)
            .await
            .expect_err("reasoning-model stop must be rejected");
        assert!(matches!(
            error,
            LlmAdapterError::InvalidProviderRequest { .. }
        ));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn deepseek_none_reasoning_disables_thinking() {
        let blobs = InMemoryBlobStore::new();
        let mut deepseek = request(Vec::new());
        deepseek.model = model_for("deepseek", "deepseek-v4-pro");
        deepseek.reasoning_effort = Some("none".to_owned());
        let materialized = materialize_create_request(&blobs, &deepseek)
            .await
            .expect("non-thinking DeepSeek request");
        assert_eq!(materialized.reasoning_effort, None);
        assert_eq!(materialized.extra["thinking"], json!({"type":"disabled"}));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn openai_completions_forwards_every_vocabulary_effort() {
        let blobs = InMemoryBlobStore::new();
        for &effort in crate::params::OPENAI_COMPLETIONS_REASONING_EFFORT_TIERS {
            let mut openai = request(Vec::new());
            openai.model = model_for("openai", "gpt-6.1-terra");
            openai.reasoning_effort = Some(effort.to_owned());
            let materialized = materialize_create_request(&blobs, &openai)
                .await
                .unwrap_or_else(|error| panic!("{effort}: {error}"));
            assert_eq!(materialized.reasoning_effort.as_deref(), Some(effort));
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn deepseek_thinking_omits_auto_tool_choice_and_rejects_forced_choices() {
        let blobs = InMemoryBlobStore::new();
        let mut automatic = request(Vec::new());
        automatic.model = model_for("deepseek", "deepseek-v4-pro");
        automatic.tool_choice = Some(ToolChoice::Auto);
        let automatic = materialize_create_request(&blobs, &automatic)
            .await
            .expect("automatic DeepSeek thinking request");
        assert_eq!(automatic.tool_choice, None);

        let mut forced = request(Vec::new());
        forced.model = model_for("deepseek", "deepseek-v4-pro");
        forced.tool_choice = Some(ToolChoice::RequiredAny);
        assert!(matches!(
            materialize_create_request(&blobs, &forced).await,
            Err(LlmAdapterError::InvalidProviderRequest { .. })
        ));

        let mut non_thinking = forced;
        non_thinking.reasoning_effort = Some("none".to_owned());
        let non_thinking = materialize_create_request(&blobs, &non_thinking)
            .await
            .expect("forced non-thinking DeepSeek request");
        assert!(matches!(
            non_thinking.tool_choice,
            Some(oai_c::CompletionToolChoice::Mode(
                oai_c::CompletionToolChoiceMode::Required
            ))
        ));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn folds_images_and_pdfs_into_one_user_message() {
        let blobs = InMemoryBlobStore::new();
        let image_ref = blobs.put_bytes(vec![1, 2, 3]).await.expect("store image");
        let pdf_ref = blobs
            .put_bytes(b"%PDF-test".to_vec())
            .await
            .expect("store PDF");
        let source = ContextEntrySource::RunInput {
            run_id: RunId::new(1),
            input_index: 0,
        };
        let mut image = entry(
            1,
            ContextEntryKind::Message {
                role: ContextMessageRole::User,
            },
            source.clone(),
            image_ref,
        );
        image.content.media_type = Some("image/png".to_owned());
        let mut pdf = entry(
            2,
            ContextEntryKind::Message {
                role: ContextMessageRole::User,
            },
            source,
            pdf_ref,
        );
        pdf.content.media_type = Some("application/pdf".to_owned());
        pdf.preview = Some("[document: brief.pdf]".to_owned());

        let value = serde_json::to_value(
            materialize_create_request(&blobs, &request(vec![image, pdf]))
                .await
                .expect("materialize"),
        )
        .expect("json");

        let messages = value["messages"].as_array().expect("messages");
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0]["role"], "user");
        let parts = messages[0]["content"].as_array().expect("parts");
        assert_eq!(parts.len(), 4, "announcement + image, announcement + file");
        assert_eq!(parts[0]["type"], "text");
        assert_eq!(
            parts[0]["text"],
            format!(
                "[image · {} · image/png]",
                harness::media::media_handle(&BlobRef::from_bytes(&[1, 2, 3]))
            )
        );
        assert_eq!(parts[1]["type"], "image_url");
        assert_eq!(parts[1]["image_url"]["url"], "data:image/png;base64,AQID");
        assert_eq!(parts[2]["type"], "text");
        assert!(
            parts[2]["text"]
                .as_str()
                .expect("announcement")
                .starts_with("[document: brief.pdf · media:")
        );
        assert_eq!(parts[3]["type"], "file");
        assert_eq!(parts[3]["file"]["filename"], "brief.pdf");
        assert!(
            parts[3]["file"]["file_data"]
                .as_str()
                .expect("file data")
                .starts_with("data:application/pdf;base64,")
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn folds_assistant_tool_calls_and_materializes_tool_results() {
        let blobs = InMemoryBlobStore::new();
        let assistant_ref = blobs.insert_text("Checking").await;
        let raw_call = json!({
            "id": "call_1",
            "type": "function",
            "function": { "name": "read_file", "arguments": "{\"path\":\"README.md\"}" }
        });
        let call_ref = put_json(&blobs, &raw_call).await.expect("call");
        let result_ref = blobs.insert_text("contents").await;
        let assistant_source = ContextEntrySource::AssistantOutput {
            run_id: RunId::new(1),
            turn_id: TurnId::new(1),
        };
        let mut call = entry(
            2,
            ContextEntryKind::ToolCall {
                call_id: ToolCallId::try_new("call_1").expect("call id"),
                name: ToolName::try_new("read_file").expect("tool name"),
            },
            assistant_source.clone(),
            call_ref,
        );
        call.content.media_type = Some(MEDIA_TYPE_JSON.to_owned());
        call.content.provider_kind = Some(OPENAI_COMPLETIONS_TOOL_CALL_PROVIDER_KIND.to_owned());
        let entries = vec![
            entry(
                1,
                ContextEntryKind::Message {
                    role: ContextMessageRole::Assistant,
                },
                assistant_source,
                assistant_ref,
            ),
            call,
            entry(
                3,
                ContextEntryKind::ToolResult {
                    call_id: ToolCallId::try_new("call_1").expect("call id"),
                    is_error: false,
                },
                ContextEntrySource::Tool {
                    run_id: RunId::new(1),
                    turn_id: TurnId::new(1),
                    batch_id: None,
                },
                result_ref,
            ),
        ];

        let value = serde_json::to_value(
            materialize_create_request(&blobs, &request(entries))
                .await
                .expect("materialize"),
        )
        .expect("json");

        assert_eq!(value["messages"].as_array().expect("messages").len(), 2);
        assert_eq!(value["messages"][0]["role"], "assistant");
        assert_eq!(value["messages"][0]["content"], "Checking");
        assert_eq!(value["messages"][0]["tool_calls"][0], raw_call);
        assert_eq!(
            value["messages"][1],
            json!({ "role": "tool", "content": "contents", "tool_call_id": "call_1" })
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn rejects_foreign_provider_native_context() {
        let blobs = InMemoryBlobStore::new();
        let content_ref = put_json(&blobs, &json!({ "role": "assistant" }))
            .await
            .expect("content");
        let mut native = entry(
            1,
            ContextEntryKind::ProviderOpaque,
            ContextEntrySource::AssistantOutput {
                run_id: RunId::new(1),
                turn_id: TurnId::new(1),
            },
            content_ref,
        );
        native.content.media_type = Some(MEDIA_TYPE_JSON.to_owned());
        native.content.provider_kind = Some("openai.responses.message".to_owned());

        let error = materialize_create_request(&blobs, &request(vec![native]))
            .await
            .expect_err("foreign native context must fail");

        assert!(matches!(error, LlmAdapterError::RequestKindMismatch { .. }));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn assistant_content_projects_and_replays_exact_text_with_bounded_previews() {
        let blobs = InMemoryBlobStore::new();
        let long_text = "héllo 🦀\n".repeat(1000);
        let authored_json =
            r#"{"type":"message","content":[{"type":"output_text","text":"literal JSON"}]}"#;
        for (message, expected, provider_kind) in [
            (
                json!({"content": long_text}),
                long_text,
                OPENAI_COMPLETIONS_MESSAGE_PROVIDER_KIND,
            ),
            (
                json!({"content": authored_json}),
                authored_json.to_owned(),
                OPENAI_COMPLETIONS_MESSAGE_PROVIDER_KIND,
            ),
            (
                json!({"content": "\"quoted answer\""}),
                "\"quoted answer\"".to_owned(),
                OPENAI_COMPLETIONS_MESSAGE_PROVIDER_KIND,
            ),
            (
                json!({"content": [{"type":"text","text":"hello "},{"type":"text","text":"world"}]}),
                "hello world".to_owned(),
                OPENAI_COMPLETIONS_MESSAGE_PROVIDER_KIND,
            ),
            (
                json!({"content": null, "refusal": "I cannot do that."}),
                "I cannot do that.".to_owned(),
                OPENAI_COMPLETIONS_MESSAGE_PROVIDER_KIND,
            ),
        ] {
            let raw = json!({
                "id": "chatcmpl_content",
                "choices": [{"index": 0, "finish_reason": "stop", "message": {
                    "role": "assistant", "content": message["content"], "refusal": message["refusal"]
                }}]
            });
            let response = ApiResponse {
                parsed: serde_json::from_value(raw.clone()).expect("response"),
                raw_json: raw,
                status: 200,
                headers: HeaderSnapshot::default(),
            };
            let result =
                result_from_response(&blobs, &generation_request(request(Vec::new())), &response)
                    .await
                    .expect("result");
            assert_eq!(result.status, LlmGenerationStatus::Succeeded);
            assert_eq!(result.context_entries.len(), 1);
            let input = result.context_entries.into_iter().next().unwrap();
            let content = input.content.clone();
            assert_eq!(
                read_json(&blobs, &content.content_ref).await.unwrap(),
                response.raw_json["choices"][0]["message"]
            );
            assert_eq!(content.media_type.as_deref(), Some("application/json"));
            assert_eq!(content.provider_kind.as_deref(), Some(provider_kind));
            assert!(input.preview.as_ref().unwrap().chars().count() <= 256);
            assert_eq!(
                api_projection::project_content_text(&blobs, &content)
                    .await
                    .unwrap(),
                Some(expected.clone())
            );
            let entry = ContextEntry {
                entry_id: ContextEntryId::new(1),
                key: None,
                kind: input.kind,
                source: ContextEntrySource::AssistantOutput {
                    run_id: result.run_id,
                    turn_id: result.turn_id,
                },
                content: input.content,
                preview: input.preview,
                origin: input.origin,
                provenance_ref: input.provenance_ref,
                token_estimate: input.token_estimate,
                supersedes: None,
            };
            let view = api_projection::CoreAgentProjector::new(&blobs)
                .project_context_entry(&entry, None)
                .await
                .unwrap();
            // Message views return full text; the entry preview stays bounded.
            assert!(!view.text_truncated);
            assert_eq!(view.text.as_deref(), Some(expected.as_str()));
            let replay = materialize_create_request(&blobs, &request(vec![entry]))
                .await
                .unwrap();
            assert_eq!(replay.messages.len(), 1);
            assert_eq!(replay.messages[0].text(), expected);
            if message["refusal"].is_string() {
                assert_eq!(
                    replay.messages[0].refusal.as_deref(),
                    Some(expected.as_str())
                );
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn maps_refusal_tool_call_usage_and_finish_facts() {
        let blobs = InMemoryBlobStore::new();
        let raw = json!({
            "id": "chatcmpl_1",
            "choices": [{
                "index": 0,
                "finish_reason": "tool_calls",
                "message": {
                    "role": "assistant",
                    "content": null,
                    "refusal": "I cannot do that.",
                    "tool_calls": [{
                        "id": "call_1",
                        "type": "function",
                        "function": { "name": "safe_tool", "arguments": "not-json" }
                    }]
                }
            }],
            "usage": {
                "prompt_tokens": 10,
                "completion_tokens": 4,
                "total_tokens": 14,
                "completion_tokens_details": { "reasoning_tokens": 2 }
            }
        });
        let parsed: oai_c::Completion = serde_json::from_value(raw.clone()).expect("completion");
        let response = ApiResponse {
            parsed,
            raw_json: raw,
            status: 200,
            headers: HeaderSnapshot::default(),
        };

        let result =
            result_from_response(&blobs, &generation_request(request(Vec::new())), &response)
                .await
                .expect("result");

        assert_eq!(result.facts.finish, LlmFinish::ToolCalls);
        assert_eq!(
            result.facts.provider_response_id.as_deref(),
            Some("chatcmpl_1")
        );
        assert_eq!(
            result
                .facts
                .usage
                .as_ref()
                .and_then(|usage| usage.input_tokens),
            Some(10)
        );
        assert_eq!(
            result
                .facts
                .usage
                .as_ref()
                .and_then(|usage| usage.reasoning_tokens),
            Some(2)
        );
        assert_eq!(result.context_entries.len(), 2);
        assert_eq!(
            result.context_entries[0].content.provider_kind.as_deref(),
            Some(OPENAI_COMPLETIONS_MESSAGE_PROVIDER_KIND)
        );
        assert!(
            result
                .context_entries
                .iter()
                .find(|entry| matches!(&entry.kind, ContextEntryKind::ToolCall { .. }))
                .expect("tool-call context entry")
                .preview
                .is_none(),
            "tool-call arguments must remain CAS-backed instead of being copied into preview",
        );
        assert_eq!(result.facts.tool_calls.len(), 1);
        // Kept as sent: the runtime refuses the call and quotes them back.
        let arguments = read_text(&blobs, &result.facts.tool_calls[0].arguments_ref)
            .await
            .expect("arguments");
        assert_eq!(arguments, "not-json");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn preserves_and_exactly_replays_reasoning_extensions_with_tool_calls() {
        let blobs = InMemoryBlobStore::new();
        let raw = json!({
            "id": "chatcmpl_reasoning",
            "choices": [{
                "index": 0,
                "finish_reason": "tool_calls",
                "message": {
                    "role": "assistant",
                    "content": null,
                    "reasoning_content": "DeepSeek exact reasoning",
                    "reasoning": "OpenRouter reasoning",
                    "reasoning_details": [
                        {"type":"reasoning.text","text":"exact","signature":"sig_1"}
                    ],
                    "tool_calls": [{
                        "id":"call_reasoning",
                        "type":"function",
                        "function":{"name":"run_process","arguments":"{\"argv\":[\"echo\",\"hello\"]}"}
                    }]
                }
            }]
        });
        let response = ApiResponse {
            parsed: serde_json::from_value(raw.clone()).expect("response"),
            raw_json: raw,
            status: 200,
            headers: HeaderSnapshot::default(),
        };
        let result =
            result_from_response(&blobs, &generation_request(request(Vec::new())), &response)
                .await
                .expect("result");
        assert_eq!(result.context_entries.len(), 2);
        assert!(matches!(
            result.context_entries[0].kind,
            ContextEntryKind::ReasoningState
        ));

        let entries: Vec<ContextEntry> = result
            .context_entries
            .into_iter()
            .enumerate()
            .map(|(index, input)| ContextEntry {
                entry_id: ContextEntryId::new(index as u64 + 1),
                key: None,
                source: match input.kind {
                    ContextEntryKind::ReasoningState => ContextEntrySource::Reasoning {
                        run_id: result.run_id,
                        turn_id: result.turn_id,
                    },
                    _ => ContextEntrySource::AssistantOutput {
                        run_id: result.run_id,
                        turn_id: result.turn_id,
                    },
                },
                kind: input.kind,
                content: input.content,
                preview: input.preview,
                origin: input.origin,
                provenance_ref: input.provenance_ref,
                token_estimate: input.token_estimate,
                supersedes: None,
            })
            .collect();
        let mut replay_request = request(entries.clone());
        let mut toolset = tools::toolset::ToolsetConfig::empty();
        toolset.builtin.environment = tools::toolset::EnvironmentToolsetConfig::basic();
        replay_request.tools = tools::toolset::register_toolset(&toolset)
            .unwrap()
            .tools
            .into_values()
            .collect();
        let replay = serde_json::to_value(
            materialize_create_request(&blobs, &replay_request)
                .await
                .expect("replay"),
        )
        .expect("json");
        assert_eq!(replay["messages"].as_array().expect("messages").len(), 1);
        let replayed = &replay["messages"][0];
        assert!(replayed["content"].is_null());
        assert_eq!(replayed["reasoning_content"], "DeepSeek exact reasoning");
        assert_eq!(replayed["reasoning"], "OpenRouter reasoning");
        assert_eq!(
            replayed["reasoning_details"],
            json!([{"type":"reasoning.text","text":"exact","signature":"sig_1"}])
        );
        assert_eq!(replayed["tool_calls"][0]["id"], "call_reasoning");
        assert_eq!(
            replayed["tool_calls"],
            response.raw_json["choices"][0]["message"]["tool_calls"]
        );
        let tool_names: Vec<_> = replay["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["function"]["name"].as_str().unwrap())
            .collect();
        assert!(tool_names.contains(&"exec_command"));
        assert!(!tool_names.contains(&"run_process"));
        assert!(!tool_names.contains(&"apply_patch"));

        let deepseek_replay = serde_json::to_value(
            materialize_messages(
                &blobs,
                &entries,
                CompletionDialect::DeepSeek,
                no_run_route(CompletionDialect::DeepSeek),
            )
            .await
            .expect("DeepSeek replay"),
        )
        .expect("DeepSeek JSON");
        assert_eq!(deepseek_replay[0]["content"], "");
    }

    // Self-hosted models can emit tool-call arguments that are not a JSON object:
    // Qwen behind a vLLM XML tool parser produced the first case below in
    // production. Strict Chat Completions servers (vLLM, CoreWeave, Together) then
    // refuse every later request that replays the call, typically with
    // "Expecting value: line 1 column 46 (char 45)" or "must be a valid JSON object
    // string", so the run fails and so does every later run of the session.
    #[tokio::test(flavor = "current_thread")]
    async fn replayed_tool_call_arguments_are_always_json_object_strings() {
        for arguments in [
            Some(json!(r#"{"jql\n</parameter": "", "key\n</parameter": "#)),
            Some(json!("")),
            Some(json!("[]")),
            Some(json!("not-json")),
            None,
        ] {
            let blobs = InMemoryBlobStore::new();
            let mut function = json!({ "name": "mcp_jira__jira_search" });
            if let Some(arguments) = &arguments {
                function["arguments"] = arguments.clone();
            }
            let raw = json!({
                "id": "chatcmpl_malformed",
                "choices": [{
                    "index": 0,
                    "finish_reason": "tool_calls",
                    "message": {
                        "role": "assistant",
                        "content": null,
                        "tool_calls": [{
                            "id": "chatcmpl-tool-ad1f8d095b3740d3",
                            "type": "function",
                            "function": function
                        }]
                    }
                }]
            });
            let response = ApiResponse {
                parsed: serde_json::from_value(raw.clone()).expect("response"),
                raw_json: raw,
                status: 200,
                headers: HeaderSnapshot::default(),
            };
            let result =
                result_from_response(&blobs, &generation_request(request(Vec::new())), &response)
                    .await
                    .expect("a malformed call is still an observed call");
            assert_eq!(result.facts.tool_calls.len(), 1, "arguments {arguments:?}");

            let mut entries: Vec<ContextEntry> = result
                .context_entries
                .into_iter()
                .enumerate()
                .map(|(index, input)| ContextEntry {
                    entry_id: ContextEntryId::new(index as u64 + 1),
                    key: None,
                    source: ContextEntrySource::AssistantOutput {
                        run_id: result.run_id,
                        turn_id: result.turn_id,
                    },
                    kind: input.kind,
                    content: input.content,
                    preview: input.preview,
                    origin: input.origin,
                    provenance_ref: input.provenance_ref,
                    token_estimate: input.token_estimate,
                    supersedes: None,
                })
                .collect();
            let next_id = entries.len() as u64 + 1;
            entries.push(ContextEntry {
                entry_id: ContextEntryId::new(next_id),
                key: None,
                kind: ContextEntryKind::ToolResult {
                    call_id: ToolCallId::try_new("chatcmpl-tool-ad1f8d095b3740d3").unwrap(),
                    is_error: true,
                },
                source: ContextEntrySource::Tool {
                    run_id: result.run_id,
                    turn_id: result.turn_id,
                    batch_id: Some(harness::ToolBatchId::new(1)),
                },
                content: harness::ContentRef::text(
                    blobs
                        .insert_text("2 validation errors for call[search]")
                        .await,
                ),
                preview: None,
                origin: None,
                provenance_ref: None,
                token_estimate: None,
                supersedes: None,
            });

            let replay = serde_json::to_value(
                materialize_create_request(&blobs, &request(entries))
                    .await
                    .expect("replay"),
            )
            .expect("json");
            let replayed: Vec<&Value> = replay["messages"]
                .as_array()
                .expect("messages")
                .iter()
                .filter_map(|message| message["tool_calls"].as_array())
                .flatten()
                .collect();
            assert_eq!(replayed.len(), 1, "arguments {arguments:?}");
            let sent = &replayed[0]["function"]["arguments"];
            let parsed = sent
                .as_str()
                .and_then(|text| serde_json::from_str::<Value>(text).ok());
            assert!(
                parsed.as_ref().is_some_and(Value::is_object),
                "model emitted arguments {arguments:?}; the next request replays {sent}, \
                 which strict Chat Completions servers reject"
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn preserves_annotations_and_compatible_cache_accounting_without_replaying_annotations() {
        let blobs = InMemoryBlobStore::new();
        let raw = json!({
            "id": "chatcmpl_web",
            "choices": [{
                "index": 0,
                "finish_reason": "stop",
                "message": {
                    "role": "assistant",
                    "content": "A cited answer",
                    "refusal": "A separate refusal is retained",
                    "provider_metadata": {"trace": "retained"},
                    "annotations": [{"type":"url_citation","url_citation":{"url":"https://example.com"}}]
                }
            }],
            "usage": {
                "prompt_tokens": 10,
                "completion_tokens": 3,
                "total_tokens": 13,
                "prompt_cache_hit_tokens": 6,
                "prompt_cache_miss_tokens": 4
            }
        });
        let response = ApiResponse {
            parsed: serde_json::from_value(raw.clone()).expect("response"),
            raw_json: raw,
            status: 200,
            headers: HeaderSnapshot::default(),
        };
        let result =
            result_from_response(&blobs, &generation_request(request(Vec::new())), &response)
                .await
                .expect("result");
        let usage = result.facts.usage.expect("usage");
        assert_eq!(usage.cached_input_tokens, Some(6));
        assert_eq!(usage.cache_miss_input_tokens, Some(4));
        assert_eq!(result.context_entries.len(), 1);
        let input = &result.context_entries[0];
        assert_eq!(
            read_json(&blobs, &input.content.content_ref).await.unwrap(),
            response.raw_json["choices"][0]["message"]
        );
        let mut entry = entry(
            1,
            input.kind.clone(),
            ContextEntrySource::AssistantOutput {
                run_id: result.run_id,
                turn_id: result.turn_id,
            },
            input.content.content_ref.clone(),
        );
        entry.content = input.content.clone();
        let replay = materialize_messages(
            &blobs,
            std::slice::from_ref(&entry),
            CompletionDialect::OpenAi,
            MediaRoute::Native,
        )
        .await
        .expect("replay");
        assert_eq!(replay[0].text(), "A cited answer");
        assert!(replay[0].annotations().is_none());
        assert!(replay[0].extra.is_empty());
        assert!(replay[0].refusal.is_none());
        let view = api_projection::CoreAgentProjector::new(&blobs)
            .project_event_kind_at(
                &harness::CoreAgentEvent::Context(harness::ContextEvent::EntriesApplied {
                    retain_catalog_history: false,
                    base_revision: 0,
                    entries: vec![entry],
                }),
                0,
            )
            .await
            .unwrap();
        let view = serde_json::to_value(view).unwrap();
        assert_eq!(view["entries"][0]["citations"].as_array().unwrap().len(), 1);
        assert_eq!(
            view["entries"][0]["citations"][0]["url"],
            "https://example.com"
        );
    }

    /// A `content_filter` finish fails the turn like a provider refusal; the
    /// model's refusal text, when present, rides along in the failure.
    /// A `length` finish fails the turn but keeps the partial text; the
    /// dangling tool call is dropped and the failure names the cap.
    #[tokio::test(flavor = "current_thread")]
    async fn length_finish_fails_the_turn_but_keeps_partial_text() {
        let blobs = InMemoryBlobStore::new();
        let raw = json!({
            "id": "chatcmpl_cut",
            "choices": [{
                "index": 0,
                "finish_reason": "length",
                "message": {
                    "role": "assistant",
                    "content": "The bicycle was",
                    "tool_calls": [{
                        "id": "call_1",
                        "type": "function",
                        "function": { "name": "read_file", "arguments": "{\"path\":\"Cargo.toml\"}" }
                    }]
                }
            }],
            "usage": { "prompt_tokens": 10, "completion_tokens": 16, "total_tokens": 26 }
        });
        let response = ApiResponse {
            parsed: serde_json::from_value(raw.clone()).expect("response"),
            raw_json: raw,
            status: 200,
            headers: HeaderSnapshot::default(),
        };
        let mut request = request(Vec::new());
        request.output_limit = Some(16);

        let result = result_from_response(&blobs, &generation_request(request), &response)
            .await
            .expect("result");

        assert_eq!(result.status, LlmGenerationStatus::Failed);
        assert_eq!(result.facts.finish, LlmFinish::Length);
        assert!(result.facts.tool_calls.is_empty(), "no tool call may run");
        assert_eq!(
            result.context_entries.len(),
            1,
            "{:?}",
            result.context_entries
        );
        assert_eq!(
            result.context_entries[0].preview.as_deref(),
            Some("The bicycle was")
        );
        assert_eq!(
            api_projection::project_content_text(&blobs, &result.context_entries[0].content)
                .await
                .expect("project partial text")
                .as_deref(),
            Some("The bicycle was")
        );
        let failure = blobs
            .read_text(&result.failure_ref.expect("failure ref"))
            .await
            .expect("failure text");
        assert!(
            failure.contains("cut off at max output tokens 16 after 16 output tokens"),
            "{failure}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn content_filter_finish_fails_the_turn_with_the_refusal_text() {
        let blobs = InMemoryBlobStore::new();
        let raw = json!({
            "id": "chatcmpl_filtered",
            "choices": [{
                "index": 0,
                "finish_reason": "content_filter",
                "message": {
                    "role": "assistant",
                    "content": "partial",
                    "refusal": "I cannot do that."
                }
            }],
            "usage": { "prompt_tokens": 10, "completion_tokens": 2, "total_tokens": 12 }
        });
        let response = ApiResponse {
            parsed: serde_json::from_value(raw.clone()).expect("response"),
            raw_json: raw,
            status: 200,
            headers: HeaderSnapshot::default(),
        };

        let result =
            result_from_response(&blobs, &generation_request(request(Vec::new())), &response)
                .await
                .expect("result");

        assert_eq!(result.status, LlmGenerationStatus::Failed);
        assert_eq!(result.facts.finish, LlmFinish::ContentFilter);
        assert!(
            result.context_entries.is_empty(),
            "partial content must not land in the session log"
        );
        assert_eq!(
            result.facts.provider_response_id.as_deref(),
            Some("chatcmpl_filtered")
        );
        let failure = blobs
            .read_text(&result.failure_ref.expect("failure ref"))
            .await
            .expect("failure text");
        assert!(
            failure.contains("stopped for content_filter: I cannot do that."),
            "{failure}"
        );
    }

    #[test]
    fn compatible_failure_finish_reenters_the_retry_path() {
        for reason in ["insufficient_system_resource", "error"] {
            let raw = json!({
                "id": "chatcmpl_failed",
                "choices": [{
                    "index": 0,
                    "finish_reason": reason,
                    "message": {"role":"assistant","content":null},
                    "error": {"message":"upstream unavailable"}
                }]
            });
            let response = ApiResponse {
                parsed: serde_json::from_value(raw.clone()).expect("response"),
                raw_json: raw,
                status: 200,
                headers: HeaderSnapshot::default(),
            };
            let error = reject_failure_finish(&response).expect_err("failure finish");
            let LlmAdapterError::Provider { source, .. } = error else {
                panic!("failure finish must become a provider error");
            };
            assert!(source.retryable());
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn compaction_uses_target_budget_and_returns_recognized_summary() {
        let blobs = InMemoryBlobStore::new();
        let user_ref = blobs.insert_text("Long conversation").await;
        let task = ContextCompactionTask {
            covered_entry_ids: Vec::new(),
            tools: Vec::new(),
            input_limit_tokens: None,
            model: model(),
            request_fingerprint: "sha256:compact".to_owned(),
            context: request(vec![entry(
                1,
                ContextEntryKind::Message {
                    role: ContextMessageRole::User,
                },
                ContextEntrySource::ContextEdit,
                user_ref,
            )])
            .context,
            target_tokens: Some(256),
            input_types: None,
        };
        let materialized = materialize_compact_request(&blobs, &task)
            .await
            .expect("materialize compaction");
        assert_eq!(materialized.max_completion_tokens, Some(256));
        assert_eq!(
            materialized.messages.last().expect("instruction").role,
            "user"
        );

        let summary = "Retain the project facts. ".repeat(20);
        let raw = json!({
            "id": "chatcmpl_compact",
            "choices": [{
                "index": 0,
                "finish_reason": "stop",
                "message": { "role": "assistant", "content": summary }
            }]
        });
        let response = ApiResponse {
            parsed: serde_json::from_value(raw.clone()).expect("response"),
            raw_json: raw,
            status: 200,
            headers: HeaderSnapshot::default(),
        };
        let compact_request = ContextCompactionRequest {
            session_id: SessionId::try_new("session_test").expect("session id"),
            request: task,
        };
        let result = result_from_compact_response(&blobs, &compact_request, &response)
            .await
            .expect("result");

        assert_eq!(result.status, ContextCompactionStatus::Succeeded);
        assert_eq!(
            result.context_entries[0].content.provider_kind.as_deref(),
            Some(OPENAI_COMPLETIONS_COMPACTION_PROVIDER_KIND)
        );
        assert!(matches!(
            result.context_entries[0].kind,
            ContextEntryKind::Message {
                role: ContextMessageRole::User
            }
        ));
        let entry = &result.context_entries[0];
        assert!(entry.preview.as_ref().unwrap().len() <= 256);
        assert_eq!(
            api_projection::project_content_text(&blobs, &entry.content)
                .await
                .unwrap()
                .as_deref(),
            Some(summary.trim())
        );
    }

    async fn compaction_task(
        blobs: &InMemoryBlobStore,
        model: ModelSelection,
    ) -> ContextCompactionTask {
        let user_ref = blobs.insert_text("Long conversation").await;
        ContextCompactionTask {
            covered_entry_ids: Vec::new(),
            tools: Vec::new(),
            input_limit_tokens: None,
            model,
            request_fingerprint: "sha256:compact".to_owned(),
            context: request(vec![entry(
                1,
                ContextEntryKind::Message {
                    role: ContextMessageRole::User,
                },
                ContextEntrySource::ContextEdit,
                user_ref,
            )])
            .context,
            target_tokens: None,
            input_types: None,
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn compaction_turns_thinking_off_by_model_name_behind_any_provider_id() {
        let blobs = InMemoryBlobStore::new();
        let disabled = Some(json!({"type": "disabled"}));
        for (provider, name, thinking, enable_thinking) in [
            ("litellm", "deepseek-v4-flash", disabled.clone(), None),
            ("litellm", "glm-4.6", disabled.clone(), None),
            ("litellm", "zai/GLM-5", disabled.clone(), None),
            (
                "litellm",
                "dashscope/qwen3-235b-a22b",
                None,
                Some(json!(false)),
            ),
            ("litellm", "llama-4-maverick", None, None),
            ("openrouter", "z-ai/glm-4.6", None, None),
            ("trustedrouter", "z-ai/glm-4.6", disabled.clone(), None),
            ("openai", "gpt-6.1-terra", None, None),
        ] {
            let task = compaction_task(&blobs, model_for(provider, name)).await;
            let materialized = materialize_compact_request(&blobs, &task)
                .await
                .expect("compaction request");
            let value = serde_json::to_value(materialized).expect("json");
            assert_eq!(
                value.get("thinking").cloned(),
                thinking,
                "{provider} {name}"
            );
            assert_eq!(
                value.get("enable_thinking").cloned(),
                enable_thinking,
                "{provider} {name}"
            );
        }
    }

    /// A compatible backend that refuses every parameter it does not know.
    struct StrictParamsApi {
        served: Arc<FakeOpenAiCompletionsApi>,
        sent: Mutex<Vec<Value>>,
    }

    #[async_trait]
    impl OpenAiCompletionsApi for StrictParamsApi {
        async fn create(
            &self,
            request: oai_c::CreateCompletionRequest,
            auth: Option<llm_clients::RequestAuth<'_>>,
            endpoint: Option<&llm_clients::EndpointOverride>,
        ) -> Result<ApiResponse<oai_c::Completion>, llm_clients::LlmApiError> {
            let value = serde_json::to_value(&request).expect("json");
            let unknown = ["thinking", "enable_thinking"]
                .into_iter()
                .find(|key| value.get(key).is_some());
            self.sent.lock().expect("lock").push(value);
            if let Some(key) = unknown {
                return Err(crate::result::request_rejection_for_tests(
                    &format!("Unrecognized request argument supplied: {key}"),
                    None,
                )
                .into());
            }
            self.served.create(request, auth, endpoint).await
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn compaction_refused_for_its_thinking_switch_is_sent_again_without_it() {
        let blobs = Arc::new(InMemoryBlobStore::new());
        let api = Arc::new(StrictParamsApi {
            served: fake_api(),
            sent: Mutex::new(Vec::new()),
        });
        let adapter = OpenAiCompletionsLlmAdapter::new(api.clone(), blobs.clone());
        let request = ContextCompactionRequest {
            session_id: SessionId::try_new("session_test").expect("session id"),
            request: compaction_task(&blobs, model_for("litellm", "qwen3-max")).await,
        };

        let result = LlmCompactionAdapter::compact_context(&adapter, request)
            .await
            .expect("the request without the switch is served");

        assert_eq!(result.status, ContextCompactionStatus::Succeeded);
        let sent = api.sent.lock().expect("lock").clone();
        assert_eq!(sent.len(), 2, "{sent:?}");
        assert_eq!(sent[0]["enable_thinking"], false);
        assert!(sent[1].get("enable_thinking").is_none());
    }

    /// A tool result followed by the media its tool produced: an image and a
    /// PDF, both tool-sourced user-role message entries.
    async fn tool_result_with_media(blobs: &InMemoryBlobStore) -> Vec<ContextEntry> {
        let tool_source = ContextEntrySource::Tool {
            run_id: RunId::new(1),
            turn_id: TurnId::new(1),
            batch_id: None,
        };
        let result_ref = blobs
            .insert_text("[image 1 · media:x · image/png · 4 B]")
            .await;
        let image_ref = blobs
            .put_bytes(vec![0x89, 0x50, 0x4e, 0x47])
            .await
            .expect("store image");
        let pdf_ref = blobs
            .put_bytes(b"%PDF-1.4 fake".to_vec())
            .await
            .expect("store pdf");
        let make = |id: u64,
                    kind: ContextEntryKind,
                    content: harness::ContentRef,
                    preview: Option<&str>| {
            ContextEntry {
                entry_id: ContextEntryId::new(id),
                key: None,
                kind,
                source: tool_source.clone(),
                content,
                preview: preview.map(str::to_owned),
                origin: None,
                provenance_ref: None,
                token_estimate: None,
                supersedes: None,
            }
        };
        vec![
            make(
                1,
                ContextEntryKind::ToolResult {
                    call_id: ToolCallId::try_new("call_1").expect("call id"),
                    is_error: false,
                },
                harness::ContentRef::text(result_ref),
                None,
            ),
            make(
                2,
                ContextEntryKind::Message {
                    role: ContextMessageRole::User,
                },
                harness::ContentRef {
                    content_ref: image_ref,
                    media_type: Some("image/png".to_owned()),
                    provider_kind: None,
                },
                Some("[image]"),
            ),
            make(
                3,
                ContextEntryKind::Message {
                    role: ContextMessageRole::User,
                },
                harness::ContentRef {
                    content_ref: pdf_ref,
                    media_type: Some("application/pdf".to_owned()),
                    provider_kind: None,
                },
                Some("[document: report.pdf]"),
            ),
        ]
    }

    #[tokio::test(flavor = "current_thread")]
    async fn tool_media_entries_follow_the_tool_message_as_user_parts() {
        let blobs = InMemoryBlobStore::new();
        let entries = tool_result_with_media(&blobs).await;
        let value = serde_json::to_value(
            materialize_create_request(&blobs, &request(entries))
                .await
                .expect("materialize"),
        )
        .expect("json");
        let messages = value["messages"].as_array().expect("messages");
        assert_eq!(
            messages.len(),
            2,
            "tool message then one user message: {messages:?}"
        );
        assert_eq!(messages[0]["role"], "tool");
        assert_eq!(messages[0]["tool_call_id"], "call_1");
        assert_eq!(messages[1]["role"], "user");
        let parts = messages[1]["content"].as_array().expect("parts");
        let kinds = parts
            .iter()
            .map(|part| part["type"].as_str().unwrap_or_default())
            .collect::<Vec<_>>();
        assert_eq!(kinds, vec!["text", "image_url", "text", "file"]);
        assert!(
            parts[0]["text"]
                .as_str()
                .expect("text")
                .starts_with("[image · media:")
        );
        assert_eq!(parts[3]["file"]["filename"], "report.pdf");
    }

    /// A model the catalog describes as reading text only. Its route is
    /// limited by the input types the run records, not by its provider.
    const TEXT_ONLY_MODEL: &str = "deepseek-v4-pro";

    /// `request` on [`TEXT_ONLY_MODEL`], as run preparation records it.
    fn on_text_only_model(request: &mut LlmRequest) {
        request.model = model_for("deepseek", TEXT_ONLY_MODEL);
        request.input_types = known_input_types(&[harness::ModelInputType::Text]);
    }

    /// The request `request` lowers to when it is generated for run `run`.
    async fn materialize_for_run(
        blobs: &InMemoryBlobStore,
        request: &LlmRequest,
        run: u64,
    ) -> LlmAdapterResult<oai_c::CreateCompletionRequest> {
        let mut catalog =
            crate::tool_catalog::ToolCatalog::resolve_for_request(blobs, request).await?;
        materialize_request_with_catalog(
            blobs,
            &UnconfiguredMcpInventoryResolver,
            request,
            &mut catalog,
            Some(RunId::new(run)),
            HistoryMedia::Sent,
        )
        .await
    }

    fn run_input(run: u64, input_index: u32) -> ContextEntrySource {
        ContextEntrySource::RunInput {
            run_id: RunId::new(run),
            input_index,
        }
    }

    fn steering(run: u64) -> ContextEntrySource {
        ContextEntrySource::Steering {
            run_id: RunId::new(run),
            steering_id: harness::SteeringId::new(1),
            input_index: 0,
        }
    }

    /// A user-role media entry as admission writes it. Its blob is never
    /// stored, so lowering fails if anything reads it.
    fn unread_media(
        id: u64,
        source: ContextEntrySource,
        media_type: &str,
        preview: &str,
    ) -> ContextEntry {
        let mut media = entry(
            id,
            ContextEntryKind::Message {
                role: ContextMessageRole::User,
            },
            source,
            BlobRef::from_bytes(format!("media {id} that no request reads").as_bytes()),
        );
        media.content.media_type = Some(media_type.to_owned());
        media.preview = Some(preview.to_owned());
        media
    }

    fn text_only_note(entry: &ContextEntry, head: &str) -> String {
        format!(
            "[{head} · {} · {} not shown: this model accepts text only. Do not load it again.]",
            harness::media::media_handle(&entry.content.content_ref),
            entry.content.media_type.as_deref().expect("media type"),
        )
    }

    /// A session whose first run sent an image, a PDF and a steered image,
    /// followed by the text input of run 2.
    async fn history_with_media(blobs: &InMemoryBlobStore) -> Vec<ContextEntry> {
        let user = ContextEntryKind::Message {
            role: ContextMessageRole::User,
        };
        vec![
            entry(
                1,
                user.clone(),
                run_input(1, 0),
                blobs.insert_text("What is in these?").await,
            ),
            unread_media(2, run_input(1, 1), "image/png", "[image: cat.png]"),
            unread_media(
                3,
                run_input(1, 2),
                "application/pdf",
                "[document: report.pdf]",
            ),
            unread_media(4, steering(1), "image/jpeg", "[image]"),
            entry(
                5,
                ContextEntryKind::Message {
                    role: ContextMessageRole::Assistant,
                },
                ContextEntrySource::AssistantOutput {
                    run_id: RunId::new(1),
                    turn_id: TurnId::new(1),
                },
                blobs.insert_text("A cat and a report.").await,
            ),
            entry(
                6,
                user,
                run_input(2, 0),
                blobs.insert_text("And now?").await,
            ),
        ]
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_text_only_route_omits_tool_media_with_a_note() {
        let blobs = InMemoryBlobStore::new();
        let mut tool_request = request(tool_result_with_media(&blobs).await);
        on_text_only_model(&mut tool_request);
        // The tool ran in run 1: its media is omitted in that run and after it.
        for run in [1, 2] {
            let value = serde_json::to_value(
                materialize_for_run(&blobs, &tool_request, run)
                    .await
                    .expect("tool media never fails a text-only request"),
            )
            .expect("json");
            let messages = value["messages"].as_array().expect("messages");
            assert_eq!(messages.len(), 2, "{messages:?}");
            let user = serde_json::to_string(&messages[1]).expect("user");
            assert!(
                user.contains("not shown: this model accepts text only. Do not load it again."),
                "{user}"
            );
            assert!(!user.contains("image_url"), "{user}");
            assert!(!user.contains("file_data"), "{user}");
            assert!(user.contains("[image · media:"), "{user}");
            assert!(user.contains("[document: report.pdf · media:"), "{user}");
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_text_only_route_omits_media_of_earlier_runs_with_a_note() {
        let blobs = InMemoryBlobStore::new();
        let entries = history_with_media(&blobs).await;
        let mut history_request = request(entries.clone());
        on_text_only_model(&mut history_request);

        let materialized = materialize_for_run(&blobs, &history_request, 2)
            .await
            .expect("history media never fails a text-only request");

        assert_eq!(
            serde_json::to_value(&materialized.messages).expect("json"),
            json!([
                {"role": "user", "content": [
                    {"type": "text", "text": "What is in these?"},
                    {"type": "text", "text": text_only_note(&entries[1], "image: cat.png")},
                    {"type": "text", "text": text_only_note(&entries[2], "document: report.pdf")},
                    {"type": "text", "text": text_only_note(&entries[3], "image")}
                ]},
                {"role": "assistant", "content": "A cat and a report."},
                {"role": "user", "content": "And now?"}
            ])
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_text_only_route_refuses_media_the_current_run_brought() {
        let blobs = InMemoryBlobStore::new();
        let history = history_with_media(&blobs).await;
        let refused = |entries: Vec<ContextEntry>| {
            let blobs = &blobs;
            async move {
                let mut refused_request = request(entries);
                on_text_only_model(&mut refused_request);
                match materialize_for_run(blobs, &refused_request, 2).await {
                    Err(LlmAdapterError::InputRejected { entry_ids, message }) => (
                        entry_ids.iter().map(|id| id.as_u64()).collect::<Vec<_>>(),
                        message,
                    ),
                    other => panic!("expected the input to be refused, got {other:?}"),
                }
            }
        };

        let mut with_input = history.clone();
        with_input.push(unread_media(7, run_input(2, 1), "image/png", "[image]"));
        assert_eq!(
            refused(with_input.clone()).await,
            (
                vec![7],
                "deepseek-v4-pro accepts text only, so the attached image/png was not sent"
                    .to_owned()
            )
        );

        let mut with_steering = history.clone();
        with_steering.push(unread_media(
            7,
            steering(2),
            "application/pdf",
            "[document: a.pdf]",
        ));
        assert_eq!(
            refused(with_steering).await,
            (
                vec![7],
                "deepseek-v4-pro accepts text only, so the attached application/pdf was not sent"
                    .to_owned()
            )
        );

        let mut with_both = with_input;
        with_both.push(unread_media(8, steering(2), "image/png", "[image]"));
        with_both.push(unread_media(
            9,
            steering(2),
            "application/pdf",
            "[document: a.pdf]",
        ));
        assert_eq!(
            refused(with_both).await,
            (
                vec![7, 8, 9],
                "deepseek-v4-pro accepts text only, so the 3 attachments (image/png, \
                 application/pdf) were not sent"
                    .to_owned()
            )
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn refused_run_input_reaches_no_provider() {
        let blobs = Arc::new(InMemoryBlobStore::new());
        let api = fake_api();
        let adapter = OpenAiCompletionsLlmAdapter::new(api.clone(), blobs.clone());
        // `generation_request` generates for run 2.
        let mut refused_request = request(vec![unread_media(
            1,
            run_input(2, 0),
            "image/png",
            "[image]",
        )]);
        on_text_only_model(&mut refused_request);

        let error = adapter
            .generate(generation_request(refused_request))
            .await
            .expect_err("the run's own image is refused");

        assert!(
            matches!(&error, LlmAdapterError::InputRejected { entry_ids, .. }
                if entry_ids == &[ContextEntryId::new(1)]),
            "{error:?}"
        );
        assert!(api.seen_auth.lock().expect("lock").is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn compaction_on_a_text_only_route_omits_media_and_is_never_refused() {
        let blobs = InMemoryBlobStore::new();
        let mut entries = history_with_media(&blobs).await;
        // Media of the newest run is history to a compaction as well.
        entries.push(unread_media(7, run_input(2, 1), "image/png", "[image]"));
        let task = ContextCompactionTask {
            covered_entry_ids: Vec::new(),
            tools: Vec::new(),
            input_limit_tokens: None,
            model: model_for("deepseek", TEXT_ONLY_MODEL),
            request_fingerprint: "sha256:compact".to_owned(),
            context: request(entries.clone()).context,
            target_tokens: None,
            input_types: known_input_types(&[harness::ModelInputType::Text]),
        };

        let compact = materialize_compact_request(&blobs, &task)
            .await
            .expect("media never fails a text-only compaction");

        let messages = serde_json::to_value(&compact.messages).expect("json");
        assert_eq!(
            messages[0]["content"],
            json!([
                {"type": "text", "text": "What is in these?"},
                {"type": "text", "text": text_only_note(&entries[1], "image: cat.png")},
                {"type": "text", "text": text_only_note(&entries[2], "document: report.pdf")},
                {"type": "text", "text": text_only_note(&entries[3], "image")}
            ])
        );
        assert_eq!(
            messages[2]["content"],
            json!([
                {"type": "text", "text": "And now?"},
                {"type": "text", "text": text_only_note(&entries[6], "image")}
            ])
        );
        assert_eq!(messages[3]["content"], compaction_instruction(None));
        assert_eq!(messages.as_array().expect("messages").len(), 4);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn openai_and_openrouter_send_images_and_pdfs_of_every_run() {
        let blobs = InMemoryBlobStore::new();
        let user = ContextEntryKind::Message {
            role: ContextMessageRole::User,
        };
        let mut earlier = entry(
            1,
            user.clone(),
            run_input(1, 0),
            blobs.put_bytes(vec![1, 2, 3]).await.expect("image"),
        );
        earlier.content.media_type = Some("image/png".to_owned());
        let mut current = entry(
            2,
            user,
            run_input(2, 0),
            blobs
                .put_bytes(b"%PDF-1.4 fake".to_vec())
                .await
                .expect("pdf"),
        );
        current.content.media_type = Some("application/pdf".to_owned());

        for provider in ["openai", "openrouter"] {
            let mut media_request = request(vec![earlier.clone(), current.clone()]);
            media_request.model = model_for(provider, "test-model");
            let value = serde_json::to_value(
                materialize_for_run(&blobs, &media_request, 2)
                    .await
                    .expect("media is sent"),
            )
            .expect("json");
            let kinds = value["messages"][0]["content"]
                .as_array()
                .expect("parts")
                .iter()
                .map(|part| part["type"].as_str().unwrap_or_default().to_owned())
                .collect::<Vec<_>>();
            assert_eq!(kinds, ["text", "image_url", "text", "file"], "{provider}");
        }
    }

    const COMPATIBLE_PROVIDER: &str = "local-vllm";
    const COMPATIBLE_MODEL: &str = "qwen3-vl";

    fn no_pdf_note(entry: &ContextEntry, head: &str) -> String {
        format!(
            "[{head} · {} · application/pdf not shown: this model does not accept PDFs. Do not load it again.]",
            harness::media::media_handle(&entry.content.content_ref),
        )
    }

    #[test]
    fn each_dialect_names_the_media_its_route_takes() {
        let model = model_for("any", "m");
        let run = Some(RunId::new(2));
        assert_eq!(
            CompletionDialect::OpenAi.media_route(&model, run),
            MediaRoute::Native
        );
        assert_eq!(
            CompletionDialect::OpenRouter.media_route(&model, run),
            MediaRoute::Native
        );
        // Which models read images is the catalog's to say; the endpoint
        // decides only that PDFs do not go as OpenAI's `file` part.
        for dialect in [
            CompletionDialect::DeepSeek,
            CompletionDialect::TrustedRouter,
            CompletionDialect::Compatible,
        ] {
            assert_eq!(
                dialect.media_route(&model, run),
                MediaRoute::Limited {
                    model: "m",
                    accepts: MediaInputs::IMAGES,
                    current_run: run,
                }
            );
        }
        assert_eq!(
            CompletionDialect::for_provider(COMPATIBLE_PROVIDER),
            CompletionDialect::Compatible
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_compatible_route_sends_tool_images_and_omits_tool_pdfs_with_a_note() {
        let blobs = InMemoryBlobStore::new();
        let entries = tool_result_with_media(&blobs).await;
        let mut tool_request = request(entries.clone());
        tool_request.model = model_for(COMPATIBLE_PROVIDER, COMPATIBLE_MODEL);
        // The tool ran in run 1: its PDF is omitted in that run and after it.
        for run in [1, 2] {
            let value = serde_json::to_value(
                materialize_for_run(&blobs, &tool_request, run)
                    .await
                    .expect("a tool PDF never fails a compatible request"),
            )
            .expect("json");
            let messages = value["messages"].as_array().expect("messages");
            assert_eq!(messages.len(), 2, "{messages:?}");
            let parts = messages[1]["content"].as_array().expect("parts");
            let kinds = parts
                .iter()
                .map(|part| part["type"].as_str().unwrap_or_default())
                .collect::<Vec<_>>();
            assert_eq!(kinds, ["text", "image_url", "text"], "run {run}");
            assert_eq!(
                parts[2]["text"],
                no_pdf_note(&entries[2], "document: report.pdf")
            );
            let user = serde_json::to_string(&messages[1]).expect("user");
            assert!(!user.contains("file_data"), "{user}");
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_compatible_route_refuses_only_pdfs_the_current_run_brought() {
        let blobs = InMemoryBlobStore::new();
        let mut compatible_request = request(vec![
            unread_media(1, run_input(1, 0), "application/pdf", "[document: old.pdf]"),
            unread_media(2, run_input(2, 0), "application/pdf", "[document: a.pdf]"),
            unread_media(3, run_input(2, 1), "image/png", "[image]"),
            unread_media(4, steering(2), "application/pdf", "[document: b.pdf]"),
        ]);
        compatible_request.model = model_for(COMPATIBLE_PROVIDER, COMPATIBLE_MODEL);

        match materialize_for_run(&blobs, &compatible_request, 2).await {
            Err(LlmAdapterError::InputRejected { entry_ids, message }) => {
                assert_eq!(
                    entry_ids.iter().map(|id| id.as_u64()).collect::<Vec<_>>(),
                    [2, 4]
                );
                assert_eq!(
                    message,
                    "qwen3-vl does not accept PDFs, so the 2 attachments (application/pdf) \
                     were not sent"
                );
            }
            other => panic!("expected the PDFs to be refused, got {other:?}"),
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn compaction_on_a_compatible_route_omits_pdfs_and_keeps_images() {
        let blobs = InMemoryBlobStore::new();
        let user = ContextEntryKind::Message {
            role: ContextMessageRole::User,
        };
        let mut image = entry(
            1,
            user,
            run_input(2, 0),
            blobs.put_bytes(vec![1, 2, 3]).await.expect("image"),
        );
        image.content.media_type = Some("image/png".to_owned());
        // Media of the newest run is history to a compaction as well.
        let pdf = unread_media(2, run_input(2, 1), "application/pdf", "[document: a.pdf]");
        let task = ContextCompactionTask {
            covered_entry_ids: Vec::new(),
            tools: Vec::new(),
            input_limit_tokens: None,
            model: model_for(COMPATIBLE_PROVIDER, COMPATIBLE_MODEL),
            request_fingerprint: "sha256:compact".to_owned(),
            context: request(vec![image, pdf.clone()]).context,
            target_tokens: None,
            input_types: None,
        };

        let compact = materialize_compact_request(&blobs, &task)
            .await
            .expect("a PDF never fails a compatible compaction");

        let messages = serde_json::to_value(&compact.messages).expect("json");
        let parts = messages[0]["content"].as_array().expect("parts");
        let kinds = parts
            .iter()
            .map(|part| part["type"].as_str().unwrap_or_default())
            .collect::<Vec<_>>();
        assert_eq!(kinds, ["text", "image_url", "text"]);
        assert_eq!(parts[2]["text"], no_pdf_note(&pdf, "document: a.pdf"));
    }

    fn known_input_types(
        types: &[harness::ModelInputType],
    ) -> Option<std::collections::BTreeSet<harness::ModelInputType>> {
        Some(types.iter().copied().collect())
    }

    /// The kinds of the user parts the tool media of run 1 lowers to on
    /// `provider`, when the run records `input_types`.
    async fn tool_media_parts(
        provider: &str,
        model: &str,
        input_types: Option<std::collections::BTreeSet<harness::ModelInputType>>,
    ) -> Vec<Value> {
        let blobs = InMemoryBlobStore::new();
        let mut tool_request = request(tool_result_with_media(&blobs).await);
        tool_request.model = model_for(provider, model);
        tool_request.input_types = input_types;
        let value = serde_json::to_value(
            materialize_for_run(&blobs, &tool_request, 2)
                .await
                .expect("tool media never fails a request"),
        )
        .expect("json");
        value["messages"][1]["content"]
            .as_array()
            .expect("parts")
            .clone()
    }

    fn part_kinds(parts: &[Value]) -> Vec<&str> {
        parts
            .iter()
            .map(|part| part["type"].as_str().unwrap_or_default())
            .collect()
    }

    #[tokio::test(flavor = "current_thread")]
    async fn known_pdf_input_reopens_pdfs_on_a_compatible_route() {
        use harness::ModelInputType::{Image, Pdf, Text};
        let parts = tool_media_parts(
            COMPATIBLE_PROVIDER,
            COMPATIBLE_MODEL,
            known_input_types(&[Text, Image, Pdf]),
        )
        .await;
        assert_eq!(part_kinds(&parts), ["text", "image_url", "text", "file"]);
        assert_eq!(parts[3]["file"]["filename"], "report.pdf");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn deepseek_sends_images_unless_the_run_records_text_only() {
        use harness::ModelInputType::{Image, Text};
        for input_types in [None, known_input_types(&[Text, Image])] {
            let parts = tool_media_parts("deepseek", "deepseek-v4-flash", input_types).await;
            assert_eq!(part_kinds(&parts), ["text", "image_url", "text"]);
            assert!(
                parts[2]["text"].as_str().expect("note").ends_with(
                    "not shown: this model does not accept PDFs. Do not load it again.]"
                )
            );
        }
        let parts = tool_media_parts("deepseek", TEXT_ONLY_MODEL, known_input_types(&[Text])).await;
        assert_eq!(part_kinds(&parts), ["text", "text"]);
    }

    const NOT_MULTIMODAL: &str = "litellm.BadRequestError: OpenAIException - \
                                  deepseek-v4-flash-0731 is not a multimodal model";

    /// A compatible endpoint whose model reads no images, which nothing
    /// describes: it rejects every request that carries one.
    struct NoImagesApi {
        served: Arc<FakeOpenAiCompletionsApi>,
        sent: Mutex<Vec<Value>>,
    }

    #[async_trait]
    impl OpenAiCompletionsApi for NoImagesApi {
        async fn create(
            &self,
            request: oai_c::CreateCompletionRequest,
            auth: Option<llm_clients::RequestAuth<'_>>,
            endpoint: Option<&llm_clients::EndpointOverride>,
        ) -> Result<ApiResponse<oai_c::Completion>, llm_clients::LlmApiError> {
            let value = serde_json::to_value(&request).expect("json");
            let carries_image = value.to_string().contains("image_url");
            self.sent.lock().expect("lock").push(value);
            if carries_image {
                return Err(
                    crate::result::request_rejection_for_tests(NOT_MULTIMODAL, None).into(),
                );
            }
            self.served.create(request, auth, endpoint).await
        }
    }

    /// Generates `generation` through the runtime against [`NoImagesApi`],
    /// returning the outcome and every request the provider saw.
    async fn generate_without_image_support(
        blobs: Arc<InMemoryBlobStore>,
        generation: LlmRequest,
    ) -> (
        Result<harness::LlmGenerationResult, harness::CoreAgentIoError>,
        Vec<Value>,
    ) {
        let api = Arc::new(NoImagesApi {
            served: fake_api(),
            sent: Mutex::new(Vec::new()),
        });
        let adapter = OpenAiCompletionsLlmAdapter::new(api.clone(), blobs);
        let runtime = crate::executor::LlmRuntime::new(
            crate::executor::LlmAdapterRegistry::new()
                .with_generation_adapter(ProviderApiKind::OpenAiCompletions, Arc::new(adapter)),
        );
        let result =
            harness::CoreAgentLlm::generate(&runtime, generation_request(generation)).await;
        let sent = api.sent.lock().expect("lock").clone();
        (result, sent)
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_request_rejected_with_tool_images_is_sent_again_without_them() {
        let blobs = Arc::new(InMemoryBlobStore::new());
        let entries = tool_result_with_media(&blobs).await;
        let mut tool_request = request(entries.clone());
        tool_request.model = model_for(COMPATIBLE_PROVIDER, "deepseek-v4-flash-0731");

        let (result, sent) = generate_without_image_support(blobs, tool_request).await;

        result.expect("the request without the tool's image is served");
        assert_eq!(sent.len(), 2, "{sent:?}");
        let parts = sent[1]["messages"][1]["content"]
            .as_array()
            .expect("parts")
            .clone();
        assert_eq!(part_kinds(&parts), ["text", "text"]);
        let handle =
            |entry: &ContextEntry| harness::media::media_handle(&entry.content.content_ref);
        assert_eq!(
            parts[0]["text"],
            format!(
                "[image · {} · image/png not shown: the provider rejected a request that \
                 carried it. Do not load it again.]",
                handle(&entries[1])
            )
        );
        // Media the route never takes keeps the note that says why.
        assert!(
            parts[1]["text"]
                .as_str()
                .expect("note")
                .ends_with("not shown: this model does not accept PDFs. Do not load it again.]")
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn an_image_the_current_run_brought_is_never_withheld() {
        let blobs = Arc::new(InMemoryBlobStore::new());
        let mut image = entry(
            1,
            ContextEntryKind::Message {
                role: ContextMessageRole::User,
            },
            run_input(2, 0),
            blobs
                .put_bytes(vec![0x89, 0x50, 0x4e, 0x47])
                .await
                .expect("store image"),
        );
        image.content.media_type = Some("image/png".to_owned());
        let mut image_request = request(vec![image]);
        image_request.model = model_for(COMPATIBLE_PROVIDER, "deepseek-v4-flash-0731");

        let (result, sent) = generate_without_image_support(blobs, image_request).await;

        // Whoever attached it learns the provider refused it.
        assert_eq!(
            result,
            Err(harness::CoreAgentIoError::Rejected {
                message: NOT_MULTIMODAL.to_owned(),
                entry_ids: Vec::new(),
            })
        );
        assert_eq!(sent.len(), 1);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn known_text_only_input_withholds_media_on_a_native_route() {
        use harness::ModelInputType::Text;
        for provider in ["openai", "openrouter"] {
            let parts = tool_media_parts(provider, "text-model", known_input_types(&[Text])).await;
            assert_eq!(part_kinds(&parts), ["text", "text"], "{provider}");
            let user = serde_json::to_string(&parts).expect("parts");
            assert!(
                user.contains("not shown: this model accepts text only"),
                "{user}"
            );
        }
        // Unknown input types keep the dialect's default.
        let parts = tool_media_parts("openai", "text-model", None).await;
        assert_eq!(part_kinds(&parts), ["text", "image_url", "text", "file"]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn compaction_routes_media_by_the_recorded_input_types() {
        use harness::ModelInputType::{Image, Pdf, Text};
        let blobs = InMemoryBlobStore::new();
        let entries = tool_result_with_media(&blobs).await;
        let task = |input_types| ContextCompactionTask {
            covered_entry_ids: Vec::new(),
            tools: Vec::new(),
            input_limit_tokens: None,
            model: model_for(COMPATIBLE_PROVIDER, COMPATIBLE_MODEL),
            request_fingerprint: "sha256:compact".to_owned(),
            context: request(entries.clone()).context,
            target_tokens: None,
            input_types,
        };
        let kinds = |compact: oai_c::CreateCompletionRequest| {
            let messages = serde_json::to_value(&compact.messages).expect("json");
            messages[1]["content"]
                .as_array()
                .expect("parts")
                .iter()
                .map(|part| part["type"].as_str().unwrap_or_default().to_owned())
                .collect::<Vec<_>>()
        };
        let known =
            materialize_compact_request(&blobs, &task(known_input_types(&[Text, Image, Pdf])))
                .await
                .expect("compact");
        assert_eq!(kinds(known), ["text", "image_url", "text", "file"]);
        let unknown = materialize_compact_request(&blobs, &task(None))
            .await
            .expect("compact");
        assert_eq!(kinds(unknown), ["text", "image_url", "text"]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn omitted_media_lowers_to_the_same_bytes_on_every_request() {
        let blobs = InMemoryBlobStore::new();
        let entries = history_with_media(&blobs).await;
        let mut history_request = request(entries.clone());
        on_text_only_model(&mut history_request);
        let bytes = async |request: &LlmRequest, run: u64| {
            serde_json::to_vec(
                &materialize_for_run(&blobs, request, run)
                    .await
                    .expect("materialize"),
            )
            .expect("json")
        };

        let first = bytes(&history_request, 2).await;
        assert_eq!(first, bytes(&history_request, 2).await);

        // What run 2 sent stays a byte-identical prefix of what run 3 sends,
        // so the provider's prefix cache keeps hitting.
        let mut next_entries = entries;
        next_entries.push(entry(
            7,
            ContextEntryKind::Message {
                role: ContextMessageRole::Assistant,
            },
            ContextEntrySource::AssistantOutput {
                run_id: RunId::new(2),
                turn_id: TurnId::new(2),
            },
            blobs.insert_text("Still a cat.").await,
        ));
        let mut next_request = request(next_entries);
        on_text_only_model(&mut next_request);
        let earlier_messages = materialize_for_run(&blobs, &history_request, 2)
            .await
            .expect("run 2")
            .messages;
        let later_messages = materialize_for_run(&blobs, &next_request, 3)
            .await
            .expect("run 3")
            .messages;
        assert_eq!(
            serde_json::to_value(&later_messages[..earlier_messages.len()]).expect("json"),
            serde_json::to_value(&earlier_messages).expect("json")
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn instructions_share_the_leading_message_and_catalogs_stay_in_history() {
        let blobs = InMemoryBlobStore::new();
        let text_entry = async |id, kind, text: &str| {
            entry(
                id,
                kind,
                ContextEntrySource::ContextEdit,
                blobs.insert_text(text).await,
            )
        };
        let catalog = ContextEntryKind::Catalog {
            title: "Skills".into(),
        };
        let user = ContextEntryKind::Message {
            role: ContextMessageRole::User,
        };
        let original = text_entry(2, catalog.clone(), "skill-a").await;
        let mut update = text_entry(6, catalog, "skill-b").await;
        update.supersedes = Some(original.entry_id);
        let entries = vec![
            text_entry(1, ContextEntryKind::Instructions, "Profile").await,
            original,
            text_entry(3, ContextEntryKind::Instructions, "Environment").await,
            text_entry(4, user.clone(), "List skills").await,
            text_entry(
                5,
                ContextEntryKind::Message {
                    role: ContextMessageRole::Assistant,
                },
                "skill-a",
            )
            .await,
            update,
            text_entry(7, user, "List skills again").await,
        ];
        for (provider, expected_role) in [
            ("openai", "developer"),
            ("openrouter", "developer"),
            ("deepseek", "system"),
            ("trustedrouter", "system"),
            ("local-qwen", "system"),
        ] {
            let dialect = CompletionDialect::for_provider(provider);
            let before =
                materialize_messages(&blobs, &entries[..5], dialect, no_run_route(dialect))
                    .await
                    .unwrap();
            let (messages, positions) =
                materialize_messages_tracked(&blobs, &entries, dialect, no_run_route(dialect))
                    .await
                    .unwrap();
            assert!(
                messages.starts_with(&before),
                "{provider}: catalog refresh rewrote history"
            );
            assert_eq!(
                serde_json::to_value(&messages).unwrap(),
                json!([
                    {"role": expected_role, "content": "Profile\n\nEnvironment"},
                    {"role": "user", "content": [
                        {"type": "text", "text": "Skills:\n\nskill-a"},
                        {"type": "text", "text": "List skills"}
                    ]},
                    {"role": "assistant", "content": "skill-a"},
                    {"role": "user", "content": [
                        {"type": "text", "text": format!("{}\n\nSkills:\n\nskill-b", crate::catalog_prompts::CATALOG_UPDATE_HEADER)},
                        {"type": "text", "text": "List skills again"}
                    ]}
                ]),
                "{provider}"
            );
            assert_eq!(
                positions,
                [(1, 0), (3, 0), (2, 1), (4, 1), (5, 2), (6, 3), (7, 3)]
                    .map(|(id, index)| (ContextEntryId::new(id), index))
            );

            let task = ContextCompactionTask {
                model: model_for(provider, "test-model"),
                context: request(entries.clone()).context,
                request_fingerprint: "compact".into(),
                target_tokens: None,
                covered_entry_ids: vec![],
                tools: vec![],
                input_limit_tokens: None,
                input_types: None,
            };
            let compact = materialize_compact_request(&blobs, &task).await.unwrap();
            assert!(
                compact.messages.starts_with(&messages),
                "{provider}: compaction context"
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn blank_instruction_layers_have_no_message_or_request_position() {
        let blobs = InMemoryBlobStore::new();
        let layer = async |id, text: &str| {
            entry(
                id,
                ContextEntryKind::Instructions,
                ContextEntrySource::ContextEdit,
                blobs.insert_text(text).await,
            )
        };
        let entries = [
            layer(1, "  Keep the indentation.\n").await,
            layer(2, "").await,
            layer(3, " \t\n").await,
            entry(
                4,
                ContextEntryKind::Message {
                    role: ContextMessageRole::User,
                },
                ContextEntrySource::ContextEdit,
                blobs.insert_text("Hello").await,
            ),
        ];
        let user = oai_c::CompletionMessage::user("Hello");
        let (mixed, positions) = materialize_messages_tracked(
            &blobs,
            &entries,
            CompletionDialect::Compatible,
            MediaRoute::Native,
        )
        .await
        .unwrap();
        assert_eq!(
            mixed,
            [
                text_message("system", "  Keep the indentation.\n".into()),
                user.clone()
            ]
        );
        assert_eq!(
            positions,
            [(entries[0].entry_id, 0), (entries[3].entry_id, 1)]
        );

        let (all_blank, positions) = materialize_messages_tracked(
            &blobs,
            &entries[1..],
            CompletionDialect::Compatible,
            MediaRoute::Native,
        )
        .await
        .unwrap();
        assert_eq!(all_blank, [user]);
        assert_eq!(positions, [(entries[3].entry_id, 0)]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn tracked_lowering_maps_each_entry_to_its_message() {
        let blobs = InMemoryBlobStore::new();
        let text = blobs.insert_text("hello").await;
        let source = ContextEntrySource::RunInput {
            run_id: RunId::new(1),
            input_index: 0,
        };
        let message = |id: u64, role: ContextMessageRole| {
            entry(
                id,
                ContextEntryKind::Message { role },
                source.clone(),
                text.clone(),
            )
        };
        let entries = vec![
            message(1, ContextMessageRole::User),
            message(2, ContextMessageRole::Assistant),
            message(3, ContextMessageRole::User),
        ];

        let (messages, positions) = materialize_messages_tracked(
            &blobs,
            &entries,
            CompletionDialect::OpenAi,
            MediaRoute::Native,
        )
        .await
        .expect("materialize");

        assert_eq!(messages.len(), 3);
        assert_eq!(
            positions,
            [(1, 0), (2, 1), (3, 2)].map(|(id, index)| (ContextEntryId::new(id), index))
        );
    }

    fn completions_rejection(message: &str, param: Value) -> llm_clients::ProviderHttpError {
        crate::result::request_rejection_for_tests(
            message,
            Some(json!({
                "error": {
                    "message": message,
                    "type": "invalid_request_error",
                    "param": param,
                    "code": null,
                }
            })),
        )
    }

    const DESERIALIZE_REJECTION: &str = "Failed to deserialize the JSON body into the target \
        type: messages[1]: unknown variant `image_url`, expected `text` at line 1 column 250";

    #[test]
    fn an_openai_rejection_cites_the_message_its_param_or_message_names() {
        for (message, param, expected) in [
            (
                "Invalid 'messages[3].content[1].image_url.url'. Expected a valid URL, but got \
                 a value with an invalid format.",
                json!("messages[3].content[1].image_url.url"),
                3,
            ),
            (
                "Invalid parameter: messages with role 'tool' must be a response to a \
                 preceeding message with 'tool_calls'.",
                json!("messages.[4].role"),
                4,
            ),
            (
                "None is not of type 'string' - 'messages.2.content'",
                Value::Null,
                2,
            ),
            (
                "'$.messages[1].content' is invalid. Please check the API reference: \
                 https://platform.openai.com/docs/api-reference.",
                Value::Null,
                1,
            ),
        ] {
            assert_eq!(
                rejected_message_positions(
                    CompletionDialect::OpenAi,
                    &completions_rejection(message, param)
                ),
                [expected],
                "{message}"
            );
        }
    }

    #[test]
    fn a_compatible_rejection_is_read_in_the_wire_forms_only() {
        for dialect in [CompletionDialect::DeepSeek, CompletionDialect::Compatible] {
            assert_eq!(
                rejected_message_positions(
                    dialect,
                    &completions_rejection(DESERIALIZE_REJECTION, Value::Null)
                ),
                [1],
                "{dialect:?}"
            );
            // An upstream's dotted path, relayed: it may count another request.
            let relayed = "litellm.BadRequestError: AnthropicException - \
                           messages.1.content.0.image.source.base64: image exceeds 5 MB maximum";
            assert!(
                rejected_message_positions(dialect, &completions_rejection(relayed, Value::Null))
                    .is_empty(),
                "{dialect:?}"
            );
        }
    }

    #[test]
    fn nothing_a_relaying_route_cites_is_attributed() {
        for message in [
            DESERIALIZE_REJECTION,
            "Invalid 'messages[3].content[1].image_url.url'.",
            "messages.1.content.0.image.source.base64: image exceeds 5 MB maximum",
        ] {
            for provider in ["openrouter", "trustedrouter"] {
                assert!(
                    rejected_message_positions(
                        CompletionDialect::for_provider(provider),
                        &completions_rejection(message, json!("messages[3]"))
                    )
                    .is_empty(),
                    "{provider}: {message}"
                );
            }
        }
    }

    #[test]
    fn a_rejection_that_names_no_message_cites_none() {
        for (message, param) in [
            (
                "Invalid value: 'ultra'. Supported values are: 'low', 'medium', and 'high'.",
                json!("reasoning_effort"),
            ),
            (
                "You uploaded an unsupported image. Please make sure your image is valid.",
                Value::Null,
            ),
            (
                "Invalid parameter: messages with role 'tool' must be a response to a \
                 preceeding message with 'tool_calls'.",
                json!("messages"),
            ),
            (
                "Missing required parameter: 'tools[0].function'.",
                json!("tools[0].function"),
            ),
            ("[] is too short - 'messages'", json!("messages")),
        ] {
            for dialect in [
                CompletionDialect::OpenAi,
                CompletionDialect::DeepSeek,
                CompletionDialect::OpenRouter,
                CompletionDialect::TrustedRouter,
                CompletionDialect::Compatible,
            ] {
                assert!(
                    rejected_message_positions(
                        dialect,
                        &completions_rejection(message, param.clone())
                    )
                    .is_empty(),
                    "{dialect:?}: {message}"
                );
            }
        }
    }
}
