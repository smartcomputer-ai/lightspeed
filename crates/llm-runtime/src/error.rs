use harness::{BlobRef, ContextEntryId, ProviderApiKind};
use thiserror::Error;

pub type LlmAdapterResult<T> = Result<T, LlmAdapterError>;

#[derive(Debug, Error)]
pub enum LlmAdapterError {
    #[error("context limit exceeded: {message}")]
    ContextLimit { message: String },
    #[error("unsupported LLM provider API kind: {api_kind:?}")]
    UnsupportedApiKind { api_kind: ProviderApiKind },

    #[error("LLM request kind does not match provider API kind: {message}")]
    RequestKindMismatch { message: String },

    #[error("missing context entry {entry_id}")]
    MissingContextEntry { entry_id: ContextEntryId },

    /// `transient` marks a store that may recover, as opposed to a blob that is
    /// not there.
    #[error("blob store failure: {message}")]
    BlobStore { message: String, transient: bool },

    #[error("blob {blob_ref} is not valid UTF-8: {message}")]
    InvalidUtf8 { blob_ref: BlobRef, message: String },

    #[error("invalid JSON in blob {blob_ref}: {message}")]
    InvalidJson { blob_ref: BlobRef, message: String },

    /// A request this runtime could not build for the provider.
    #[error("invalid provider request: {message}")]
    InvalidProviderRequest { message: String },

    /// Input the current run brought that the request's route cannot carry,
    /// decided here before any provider call. Resending fails the same way,
    /// so it ends the run like a provider's own rejection. `message` is what
    /// the user reads as the run failure, word for word; `entry_ids` are the
    /// context entries it is about.
    #[error("{message}")]
    InputRejected {
        entry_ids: Vec<ContextEntryId>,
        message: String,
    },

    /// A response the provider sent that could not be read, such as a tool
    /// name or call id outside the harness grammar. The generation was already
    /// served, so an adapter ends it as a failed result with its usage intact.
    #[error("invalid provider response: {message}")]
    InvalidProviderResponse { message: String },

    /// The provider's safety classifier declined the request. Terminal, and
    /// named so the failure shows the category instead of a malformed response.
    #[error("provider refused the request (category: {category}): {explanation}")]
    ProviderRefused {
        category: String,
        explanation: String,
    },

    #[error("model {model} does not support {feature}: {message}")]
    UnsupportedModelFeature {
        model: String,
        feature: &'static str,
        message: String,
    },

    #[error("failed to resolve credential secret for tool {tool}: {message}")]
    SecretResolution { tool: String, message: String },

    #[error("failed to resolve runtime MCP inventory for {server}: {message}")]
    McpInventory {
        server: String,
        message: String,
        transient: bool,
    },

    #[error("failed to resolve provider API key: {message}")]
    ProviderKeyResolution { message: String, transient: bool },

    /// The model provider cannot be used as configured: the universe does
    /// not declare it, or declares it without its API key. The message names
    /// the provider and where to fix it; a run fails with it unchanged and is
    /// never retried.
    #[error("{message}")]
    ProviderNotConfigured { message: String },

    /// A provider client call failed. The typed client error is retained so
    /// the runtime can preserve its retry disposition instead of flattening
    /// classification into a string. When the provider rejected the request
    /// and its message cites a request position, `rejected_entry_ids` are the
    /// context entries the adapter lowered at that position; empty for every
    /// other failure and for a rejection that cites none. `sent_history_media`
    /// says the request carried media its run did not bring, which sending it
    /// again with [`crate::media::HistoryMedia::Withheld`] would leave out.
    #[error("provider call failed: {source}")]
    Provider {
        #[source]
        source: Box<llm_clients::LlmApiError>,
        rejected_entry_ids: Vec<ContextEntryId>,
        sent_history_media: bool,
    },
}

impl LlmAdapterError {
    /// Whether the provider refused the request itself, as invalid or larger
    /// than the model accepts, rather than failing to serve it.
    pub fn is_request_rejection(&self) -> bool {
        matches!(self, Self::Provider { source, .. } if source.request_rejection().is_some())
    }
}

impl From<harness::storage::BlobStoreError> for LlmAdapterError {
    fn from(error: harness::storage::BlobStoreError) -> Self {
        Self::BlobStore {
            transient: matches!(error, harness::storage::BlobStoreError::Store { .. }),
            message: error.to_string(),
        }
    }
}

impl From<llm_clients::LlmApiError> for LlmAdapterError {
    fn from(error: llm_clients::LlmApiError) -> Self {
        Self::Provider {
            source: Box::new(error),
            rejected_entry_ids: Vec::new(),
            sent_history_media: false,
        }
    }
}
