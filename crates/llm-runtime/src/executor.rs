use std::{collections::BTreeMap, sync::Arc};

use async_trait::async_trait;
use harness::{
    ContextCompactionRequest, ContextCompactionResult, CoreAgentIoError, CoreAgentLlm,
    LlmGenerationRequest, LlmGenerationResult, ProviderApiKind, storage::SessionDraftStore,
};

use crate::{
    draft_preview::DraftPreview,
    error::{LlmAdapterError, LlmAdapterResult},
    result::LlmGenerationExecution,
};

#[async_trait]
pub trait LlmGenerationAdapter: Send + Sync {
    /// Run one provider attempt. Visible text and reasoning go to `preview`
    /// while the provider streams them; the result always comes from the
    /// provider's final response, never from the preview.
    async fn generate_previewed(
        &self,
        request: LlmGenerationRequest,
        preview: &mut DraftPreview,
    ) -> LlmAdapterResult<LlmGenerationExecution>;

    /// Run one provider attempt that nobody follows live.
    async fn generate(
        &self,
        request: LlmGenerationRequest,
    ) -> LlmAdapterResult<LlmGenerationExecution> {
        self.generate_previewed(request, &mut DraftPreview::disabled())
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
        adapter
            .generate_previewed(request, &mut preview)
            .await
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
            _request: LlmGenerationRequest,
            _preview: &mut DraftPreview,
        ) -> LlmAdapterResult<LlmGenerationExecution> {
            Err(LlmAdapterError::Provider {
                source: Box::new(self.error.clone()),
                rejected_entry_ids: self.rejected_entry_ids.clone(),
            })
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

        // A provider without its API key fails the run with the words that
        // say where to set it, unprefixed.
        let not_set = LlmAdapterError::ProviderKeyNotSet {
            message: "model provider openai has no API key yet".to_owned(),
        };
        match io_error_from_adapter_error(not_set) {
            CoreAgentIoError::Failed { message } => {
                assert_eq!(message, "model provider openai has no API key yet");
            }
            other => panic!("expected a terminal failure, found {other:?}"),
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
            },
        }
    }
}
