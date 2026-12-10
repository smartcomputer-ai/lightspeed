use std::{collections::BTreeMap, sync::Arc};

use async_trait::async_trait;
use harness::{
    ContextCompactionRequest, ContextCompactionResult, CoreAgentIoError, CoreAgentLlm,
    LlmGenerationRequest, LlmGenerationResult, ProviderApiKind, storage::SessionDraftStore,
};

use crate::{
    draft_preview::DraftPreview,
    error::{LlmAdapterError, LlmAdapterResult},
    media::HistoryMedia,
    result::LlmGenerationExecution,
};

#[async_trait]
pub trait LlmGenerationAdapter: Send + Sync {
    /// Run one provider attempt. Visible text and reasoning go to `preview`
    /// while the provider streams them; the result always comes from the
    /// provider's final response, never from the preview. `history_media`
    /// says what the request does with media its run did not bring.
    async fn generate_previewed(
        &self,
        request: &LlmGenerationRequest,
        preview: &mut DraftPreview,
        history_media: HistoryMedia,
    ) -> LlmAdapterResult<LlmGenerationExecution>;

    /// Run one provider attempt that nobody follows live.
    async fn generate(
        &self,
        request: LlmGenerationRequest,
    ) -> LlmAdapterResult<LlmGenerationExecution> {
        self.generate_previewed(&request, &mut DraftPreview::disabled(), HistoryMedia::Sent)
            .await
    }
}

#[async_trait]
pub trait LlmCompactionAdapter: Send + Sync {
    fn blobs(&self) -> Option<&dyn harness::storage::BlobStore> {
        None
    }
    async fn compact_context(
        &self,
        request: ContextCompactionRequest,
    ) -> LlmAdapterResult<ContextCompactionResult>;
}

#[derive(Clone, Default)]
pub struct LlmAdapterRegistry {
    generation: BTreeMap<ProviderApiKind, Arc<dyn LlmGenerationAdapter>>,
    compaction: BTreeMap<ProviderApiKind, Arc<dyn LlmCompactionAdapter>>,
}

impl LlmAdapterRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_generation_adapter(
        mut self,
        api_kind: ProviderApiKind,
        adapter: Arc<dyn LlmGenerationAdapter>,
    ) -> Self {
        self.insert_generation_adapter(api_kind, adapter);
        self
    }

    pub fn with_compaction_adapter(
        mut self,
        api_kind: ProviderApiKind,
        adapter: Arc<dyn LlmCompactionAdapter>,
    ) -> Self {
        self.insert_compaction_adapter(api_kind, adapter);
        self
    }

    pub fn insert_generation_adapter(
        &mut self,
        api_kind: ProviderApiKind,
        adapter: Arc<dyn LlmGenerationAdapter>,
    ) {
        self.generation.insert(api_kind, adapter);
    }

    pub fn insert_compaction_adapter(
        &mut self,
        api_kind: ProviderApiKind,
        adapter: Arc<dyn LlmCompactionAdapter>,
    ) {
        self.compaction.insert(api_kind, adapter);
    }

    pub fn generation_adapter(
        &self,
        api_kind: &ProviderApiKind,
    ) -> Option<&Arc<dyn LlmGenerationAdapter>> {
        self.generation.get(api_kind)
    }

    pub fn compaction_adapter(
        &self,
        api_kind: &ProviderApiKind,
    ) -> Option<&Arc<dyn LlmCompactionAdapter>> {
        self.compaction.get(api_kind)
    }
}

#[derive(Clone)]
pub struct LlmRuntime {
    registry: LlmAdapterRegistry,
    drafts: Option<Arc<dyn SessionDraftStore>>,
}

impl LlmRuntime {
    pub fn new(registry: LlmAdapterRegistry) -> Self {
        Self {
            registry,
            drafts: None,
        }
    }

    /// Publish a display-only preview of every generation to `drafts` while
    /// its provider streams.
    pub fn with_draft_store(mut self, drafts: Arc<dyn SessionDraftStore>) -> Self {
        self.drafts = Some(drafts);
        self
    }

    async fn generate_request(
        &self,
        request: LlmGenerationRequest,
        attempt: u32,
    ) -> Result<LlmGenerationResult, CoreAgentIoError> {
        let Some(adapter) = self
            .registry
            .generation_adapter(&request.request.model.api_kind)
        else {
            return Err(CoreAgentIoError::Failed {
                message: format!(
                    "no LLM generation adapter registered for {:?}",
                    request.request.model.api_kind
                ),
            });
        };

        // The preview lives exactly as long as this attempt. A retry starts
        // a preview under its own attempt number, which replaces this one's.
        let mut preview = DraftPreview::start(self.drafts.as_ref(), &request, attempt);
        let generated = match adapter
            .generate_previewed(&request, &mut preview, HistoryMedia::Sent)
            .await
        {
            Err(rejected) if rejected_with_history_media(&rejected) => {
                // A rejection arrives before the provider streams anything,
                // so the preview is still empty.
                generate_without_history_media(adapter.as_ref(), &request, &mut preview, rejected)
                    .await
            }
            generated => generated,
        };
        generated
            .map(|execution| execution.result)
            .map_err(io_error_from_adapter_error)
    }

    async fn compact_context_request(
        &self,
        request: ContextCompactionRequest,
    ) -> Result<ContextCompactionResult, CoreAgentIoError> {
        let Some(adapter) = self
            .registry
            .compaction_adapter(&request.request.model.api_kind)
        else {
            return Err(CoreAgentIoError::Failed {
                message: format!(
                    "no LLM compaction adapter registered for {:?}",
                    request.request.model.api_kind
                ),
            });
        };

        tokio::time::timeout(
            std::time::Duration::from_secs(600),
            crate::compaction::compact(adapter.as_ref(), request),
        )
        .await
        .map_err(|_| CoreAgentIoError::Failed {
            message: "compaction exceeded its ten-minute operation budget".into(),
        })?
        .map_err(io_error_from_adapter_error)
    }
}

/// Whether `error` is the provider rejecting a request as invalid while it
/// carried media its run did not bring. A model that reads no images or PDFs,
/// and that nothing describes, is sent such media, and the session's context
/// keeps it: without a retry, every later request of the session would fail
/// the same way.
fn rejected_with_history_media(error: &LlmAdapterError) -> bool {
    let LlmAdapterError::Provider {
        source,
        sent_history_media: true,
        ..
    } = error
    else {
        return false;
    };
    source
        .request_rejection()
        .is_some_and(|rejection| rejection.kind == llm_clients::ProviderFailureKind::InvalidRequest)
}

/// Sends `request` again with the media its run did not bring withheld, after
/// `rejected` turned it down carrying that media. When the provider rejects it
/// again, the media was not what it refused, and `rejected` stands; any other
/// outcome, a transient failure included, is the retry's own.
async fn generate_without_history_media(
    adapter: &dyn LlmGenerationAdapter,
    request: &LlmGenerationRequest,
    preview: &mut DraftPreview,
    rejected: LlmAdapterError,
) -> LlmAdapterResult<LlmGenerationExecution> {
    let model = &request.request.model;
    match adapter
        .generate_previewed(request, preview, HistoryMedia::Withheld)
        .await
    {
        Ok(execution) => {
            tracing::warn!(
                session_id = %request.session_id,
                run_id = request.run_id.as_u64(),
                provider_id = %model.provider_id,
                model = %model.model,
                rejection = %rejected,
                "the provider rejected a request carrying images or PDFs from tools or earlier \
                 runs and accepted it without them; if the model reads no images or PDFs, \
                 describe its input types in a model catalog file so its requests leave them \
                 out from the start"
            );
            Ok(execution)
        }
        Err(retry) if retry.is_request_rejection() => {
            tracing::info!(
                session_id = %request.session_id,
                run_id = request.run_id.as_u64(),
                provider_id = %model.provider_id,
                model = %model.model,
                retry = %retry,
                "the provider also rejected the request without images or PDFs from tools or \
                 earlier runs; keeping the first rejection"
            );
            Err(rejected)
        }
        Err(retry) => Err(retry),
    }
}

/// Preserves the client-derived retry disposition and request rejections
/// across the generic I/O boundary. Provider errors with explicit transient
/// evidence and failures of our own stores become `Retryable`; a provider refusing
/// the request itself becomes `Rejected` with the provider's message unchanged,
/// and so does run input an adapter knows its route cannot carry, with the
/// adapter's message unchanged; every other adapter error stays terminal.
///
/// A rejection keeps the context entries the adapter attributed it to: those it
/// refused to send, or those at the request position the provider cited. A
/// request refused for its size is about no entry in particular and keeps none.
fn io_error_from_adapter_error(error: LlmAdapterError) -> CoreAgentIoError {
    match &error {
        LlmAdapterError::ContextLimit { message } => CoreAgentIoError::ContextLimit {
            message: message.clone(),
        },
        LlmAdapterError::InputRejected { entry_ids, message } => CoreAgentIoError::Rejected {
            message: message.clone(),
            entry_ids: entry_ids.clone(),
        },
        LlmAdapterError::Provider { source, .. } if source.retryable() => {
            CoreAgentIoError::Retryable {
                retry_after: source.retry_after(),
                message: error.to_string(),
            }
        }
        LlmAdapterError::BlobStore {
            transient: true, ..
        }
        | LlmAdapterError::ProviderKeyResolution {
            transient: true, ..
        }
        | LlmAdapterError::McpInventory {
            transient: true, ..
        } => CoreAgentIoError::Retryable {
            retry_after: None,
            message: error.to_string(),
        },
        LlmAdapterError::Provider {
            source,
            rejected_entry_ids,
            ..
        } => match source.request_rejection() {
            Some(rejection)
                if rejection.kind == llm_clients::ProviderFailureKind::ContextLength =>
            {
                CoreAgentIoError::ContextLimit {
                    message: rejection.message.clone(),
                }
            }
            Some(rejection) => CoreAgentIoError::Rejected {
                message: rejection.message.clone(),
                entry_ids: rejected_entry_ids.clone(),
            },
            None => CoreAgentIoError::Failed {
                message: error.to_string(),
            },
        },
        _ => CoreAgentIoError::Failed {
            message: error.to_string(),
        },
    }
}

#[async_trait]
impl CoreAgentLlm for LlmRuntime {
    async fn generate(
        &self,
        request: LlmGenerationRequest,
    ) -> Result<LlmGenerationResult, CoreAgentIoError> {
        self.generate_request(request, 1).await
    }

    async fn generate_attempt(
        &self,
        request: LlmGenerationRequest,
        attempt: u32,
    ) -> Result<LlmGenerationResult, CoreAgentIoError> {
        self.generate_request(request, attempt).await
    }

    async fn compact_context(
        &self,
        request: ContextCompactionRequest,
    ) -> Result<ContextCompactionResult, CoreAgentIoError> {
        self.compact_context_request(request).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::LlmAdapterError;
    use harness::{ContextSnapshot, LlmRequest, ModelSelection, RunId, SessionId, TurnId};

    struct FailingAdapter {
        error: llm_clients::LlmApiError,
        /// The entries the adapter attributes a rejection to.
        rejected_entry_ids: Vec<harness::ContextEntryId>,
    }

    #[async_trait]
    impl LlmGenerationAdapter for FailingAdapter {
        async fn generate_previewed(
            &self,
            _request: &LlmGenerationRequest,
            _preview: &mut DraftPreview,
            _history_media: HistoryMedia,
        ) -> LlmAdapterResult<LlmGenerationExecution> {
            Err(LlmAdapterError::Provider {
                source: Box::new(self.error.clone()),
                rejected_entry_ids: self.rejected_entry_ids.clone(),
                sent_history_media: false,
            })
        }
    }

    type Respond = dyn Fn(HistoryMedia) -> LlmAdapterResult<LlmGenerationExecution> + Send + Sync;

    /// Answers each attempt by what it does with history media, and records
    /// the attempts in order.
    struct ScriptedAdapter {
        respond: Box<Respond>,
        seen: std::sync::Mutex<Vec<HistoryMedia>>,
    }

    #[async_trait]
    impl LlmGenerationAdapter for ScriptedAdapter {
        async fn generate_previewed(
            &self,
            _request: &LlmGenerationRequest,
            _preview: &mut DraftPreview,
            history_media: HistoryMedia,
        ) -> LlmAdapterResult<LlmGenerationExecution> {
            self.seen.lock().expect("lock").push(history_media);
            (self.respond)(history_media)
        }
    }

    async fn scripted_generate(
        respond: impl Fn(HistoryMedia) -> LlmAdapterResult<LlmGenerationExecution>
        + Send
        + Sync
        + 'static,
    ) -> (
        Result<LlmGenerationResult, CoreAgentIoError>,
        Vec<HistoryMedia>,
    ) {
        let adapter = Arc::new(ScriptedAdapter {
            respond: Box::new(respond),
            seen: std::sync::Mutex::new(Vec::new()),
        });
        let registry = LlmAdapterRegistry::new()
            .with_generation_adapter(ProviderApiKind::OpenAiResponses, adapter.clone());
        let result = CoreAgentLlm::generate(&LlmRuntime::new(registry), request()).await;
        let seen = adapter.seen.lock().expect("lock").clone();
        (result, seen)
    }

    fn rejection_with_history_media(
        kind: llm_clients::ProviderFailureKind,
        message: &str,
        rejected: &[u64],
    ) -> LlmAdapterError {
        LlmAdapterError::Provider {
            source: Box::new(http_error(400, kind, message)),
            rejected_entry_ids: entry_ids(rejected),
            sent_history_media: true,
        }
    }

    fn generated() -> LlmGenerationExecution {
        LlmGenerationExecution {
            result: crate::result::failed_generation_result(RunId::new(1), TurnId::new(1)),
            debug_dumps: None,
        }
    }

    const NOT_MULTIMODAL: &str = "litellm.BadRequestError: OpenAIException - \
                                  deepseek-v4-flash-0731 is not a multimodal model";

    #[tokio::test(flavor = "current_thread")]
    async fn a_request_rejected_with_history_media_is_sent_again_without_it() {
        let (result, seen) = scripted_generate(|history_media| match history_media {
            HistoryMedia::Sent => Err(rejection_with_history_media(
                llm_clients::ProviderFailureKind::InvalidRequest,
                NOT_MULTIMODAL,
                &[],
            )),
            HistoryMedia::Withheld => Ok(generated()),
        })
        .await;

        assert_eq!(result, Ok(generated().result));
        assert_eq!(seen, [HistoryMedia::Sent, HistoryMedia::Withheld]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_retry_rejected_again_keeps_the_first_rejection() {
        let (result, seen) = scripted_generate(|history_media| {
            Err(match history_media {
                HistoryMedia::Sent => rejection_with_history_media(
                    llm_clients::ProviderFailureKind::InvalidRequest,
                    NOT_MULTIMODAL,
                    &[4],
                ),
                HistoryMedia::Withheld => LlmAdapterError::Provider {
                    source: Box::new(http_error(
                        400,
                        llm_clients::ProviderFailureKind::InvalidRequest,
                        "unknown parameter",
                    )),
                    rejected_entry_ids: Vec::new(),
                    sent_history_media: false,
                },
            })
        })
        .await;

        assert_eq!(
            result,
            Err(CoreAgentIoError::Rejected {
                message: NOT_MULTIMODAL.to_owned(),
                entry_ids: entry_ids(&[4]),
            })
        );
        assert_eq!(seen, [HistoryMedia::Sent, HistoryMedia::Withheld]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_retry_that_fails_otherwise_reports_its_own_failure() {
        let (result, seen) = scripted_generate(|history_media| match history_media {
            HistoryMedia::Sent => Err(rejection_with_history_media(
                llm_clients::ProviderFailureKind::InvalidRequest,
                NOT_MULTIMODAL,
                &[],
            )),
            HistoryMedia::Withheld => Err(LlmAdapterError::from(llm_clients::LlmApiError::from(
                llm_clients::TransportError::new("connection reset", true),
            ))),
        })
        .await;

        assert!(
            matches!(&result, Err(CoreAgentIoError::Retryable { message, .. })
                if message.contains("connection reset")),
            "{result:?}"
        );
        assert_eq!(seen, [HistoryMedia::Sent, HistoryMedia::Withheld]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn only_an_invalid_request_that_carried_history_media_is_sent_again() {
        let without_history_media = || LlmAdapterError::Provider {
            source: Box::new(http_error(
                400,
                llm_clients::ProviderFailureKind::InvalidRequest,
                NOT_MULTIMODAL,
            )),
            rejected_entry_ids: Vec::new(),
            sent_history_media: false,
        };
        let too_long = || {
            rejection_with_history_media(
                llm_clients::ProviderFailureKind::ContextLength,
                "prompt is too long",
                &[],
            )
        };
        let denied = || LlmAdapterError::Provider {
            source: Box::new(http_error(
                403,
                llm_clients::ProviderFailureKind::AccessDenied,
                "denied",
            )),
            rejected_entry_ids: Vec::new(),
            sent_history_media: true,
        };
        let cases: [fn() -> LlmAdapterError; 3] = [without_history_media, too_long, denied];
        for error in cases {
            let (result, seen) = scripted_generate(move |history_media| match history_media {
                HistoryMedia::Sent => Err(error()),
                HistoryMedia::Withheld => Ok(generated()),
            })
            .await;
            assert!(result.is_err(), "{result:?}");
            assert_eq!(seen, [HistoryMedia::Sent]);
        }
    }

    async fn failing_generate(error: llm_clients::LlmApiError) -> CoreAgentIoError {
        failing_generate_about(error, &[]).await
    }

    async fn failing_generate_about(
        error: llm_clients::LlmApiError,
        rejected_entry_ids: &[u64],
    ) -> CoreAgentIoError {
        let registry = LlmAdapterRegistry::new().with_generation_adapter(
            ProviderApiKind::OpenAiResponses,
            Arc::new(FailingAdapter {
                error,
                rejected_entry_ids: entry_ids(rejected_entry_ids),
            }),
        );
        let runtime = LlmRuntime::new(registry);
        CoreAgentLlm::generate(&runtime, request())
            .await
            .expect_err("adapter errors must not become anonymous failed generations")
    }

    #[tokio::test(flavor = "current_thread")]
    async fn terminal_adapter_errors_stay_terminal() {
        let error = failing_generate(llm_clients::TransportError::new("boom", false).into()).await;
        assert!(matches!(&error, CoreAgentIoError::Failed { .. }));
        assert!(error.to_string().contains("provider call failed"));
        assert!(error.to_string().contains("boom"));
    }

    fn entry_ids(ids: &[u64]) -> Vec<harness::ContextEntryId> {
        ids.iter()
            .copied()
            .map(harness::ContextEntryId::new)
            .collect()
    }

    #[test]
    fn refused_run_input_is_a_rejection_with_the_adapter_message_and_entries_unchanged() {
        let message = "text-model accepts text only, so the attached image/png was not sent";
        assert_eq!(
            io_error_from_adapter_error(LlmAdapterError::InputRejected {
                entry_ids: entry_ids(&[7, 9]),
                message: message.to_owned(),
            }),
            CoreAgentIoError::Rejected {
                message: message.to_owned(),
                entry_ids: entry_ids(&[7, 9]),
            }
        );
    }

    #[test]
    fn a_store_that_may_recover_is_retried_and_a_missing_blob_is_not() {
        let outage = LlmAdapterError::from(harness::storage::BlobStoreError::Store {
            message: "connection reset".to_owned(),
        });
        assert!(matches!(
            io_error_from_adapter_error(outage),
            CoreAgentIoError::Retryable { .. }
        ));

        let missing = LlmAdapterError::from(harness::storage::BlobStoreError::NotFound {
            blob_ref: harness::BlobRef::from_bytes(b"gone"),
        });
        assert!(matches!(
            io_error_from_adapter_error(missing),
            CoreAgentIoError::Failed { .. }
        ));

        // A provider that is undeclared or has no API key fails the run with
        // the words that say where to fix it, unprefixed.
        for words in [
            "model provider openai has no API key yet",
            "model provider openai is not configured for this universe; add it under Models",
        ] {
            let not_configured = LlmAdapterError::ProviderNotConfigured {
                message: words.to_owned(),
            };
            match io_error_from_adapter_error(not_configured) {
                CoreAgentIoError::Failed { message } => assert_eq!(message, words),
                other => panic!("expected a terminal failure, found {other:?}"),
            }
        }

        for (transient, retried) in [(true, true), (false, false)] {
            let key = LlmAdapterError::ProviderKeyResolution {
                message: "lookup".to_owned(),
                transient,
            };
            let inventory = LlmAdapterError::McpInventory {
                server: "docs".to_owned(),
                message: "lookup".to_owned(),
                transient,
            };
            for error in [key, inventory] {
                assert_eq!(
                    matches!(
                        io_error_from_adapter_error(error),
                        CoreAgentIoError::Retryable { .. }
                    ),
                    retried
                );
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn retryable_provider_errors_preserve_the_retry_disposition() {
        let error =
            failing_generate(llm_clients::TransportError::new("connection reset", true).into())
                .await;
        let CoreAgentIoError::Retryable {
            message,
            retry_after,
        } = error
        else {
            panic!("retryable client errors must map to CoreAgentIoError::Retryable");
        };
        assert!(message.contains("connection reset"));
        assert_eq!(retry_after, None);
    }

    fn http_error(
        status: u16,
        kind: llm_clients::ProviderFailureKind,
        message: &str,
    ) -> llm_clients::LlmApiError {
        llm_clients::ProviderHttpError {
            api_kind: "anthropic:messages".to_owned(),
            status,
            kind,
            message: message.to_owned(),
            error_code: None,
            error_type: Some("invalid_request_error".to_owned()),
            retryable: kind.default_retryable(),
            retry_after: None,
            raw_json: None,
            raw_text: None,
            headers: Default::default(),
        }
        .into()
    }

    #[tokio::test(flavor = "current_thread")]
    async fn provider_request_rejections_keep_the_provider_message() {
        let message = "messages.3.content.1.image.source.base64: image dimensions exceed max \
                       allowed size for many-image requests: 2000 pixels";
        let error = failing_generate(http_error(
            400,
            llm_clients::ProviderFailureKind::InvalidRequest,
            message,
        ))
        .await;
        assert_eq!(
            error,
            CoreAgentIoError::Rejected {
                message: message.to_owned(),
                entry_ids: Vec::new(),
            }
        );

        let context = "prompt is too long: 250000 tokens > 200000 maximum";
        let error = failing_generate_about(
            http_error(
                400,
                llm_clients::ProviderFailureKind::ContextLength,
                context,
            ),
            &[4],
        )
        .await;
        assert_eq!(
            error,
            CoreAgentIoError::ContextLimit {
                message: context.to_owned()
            }
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_provider_rejection_keeps_the_entries_its_adapter_attributed() {
        let message = "messages.3.content.1.image.source.base64: image exceeds 2000 pixels";
        let error = failing_generate_about(
            http_error(
                400,
                llm_clients::ProviderFailureKind::InvalidRequest,
                message,
            ),
            &[11, 12],
        )
        .await;
        assert_eq!(
            error,
            CoreAgentIoError::Rejected {
                message: message.to_owned(),
                entry_ids: entry_ids(&[11, 12]),
            }
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn other_terminal_provider_errors_stay_failed() {
        for (status, kind) in [
            (401, llm_clients::ProviderFailureKind::Authentication),
            (403, llm_clients::ProviderFailureKind::AccessDenied),
            (404, llm_clients::ProviderFailureKind::NotFound),
            (400, llm_clients::ProviderFailureKind::ContentFilter),
        ] {
            let error = failing_generate(http_error(status, kind, "denied")).await;
            assert!(
                matches!(error, CoreAgentIoError::Failed { .. }),
                "{status}: {error:?}"
            );
        }
    }

    fn request() -> LlmGenerationRequest {
        LlmGenerationRequest {
            session_id: SessionId::new("session-a"),
            run_id: RunId::new(1),
            turn_id: TurnId::new(1),
            request: LlmRequest {
                code_mode: None,
                model: ModelSelection {
                    api_kind: ProviderApiKind::OpenAiResponses,
                    provider_id: "openai".to_owned(),
                    model: "gpt-test".to_owned(),
                },
                request_fingerprint: "sha256:test".to_owned(),
                context: ContextSnapshot {
                    api_kind: ProviderApiKind::OpenAiResponses,
                    context_revision: 0,
                    entries: Vec::new(),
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
            },
        }
    }
}
