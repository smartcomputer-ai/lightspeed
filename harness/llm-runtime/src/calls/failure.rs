//! Why a provider gave no answer, in words that the calling model can act on.

use llm_clients::{LlmApiError, ProviderFailureKind, ProviderHttpError};
use serde_json::Value;
use tools::model_call::ModelCallErrorKind;

use super::{Call, ModelCallError, ModelRoute, Provider};
use crate::{ProviderKeyError, ResolvedModelProvider};

/// A provider may send back much of the request, or a page of HTML.
const MAX_DETAIL_CHARS: usize = 1000;

pub(super) fn unresolved(error: ProviderKeyError) -> ModelCallError {
    ModelCallError {
        retryable: matches!(error, ProviderKeyError::Backend { .. }),
        ..ModelCallError::new(ModelCallErrorKind::Unavailable, error.to_string())
    }
}

impl Call<'_> {
    pub(super) fn failed(&self, provider: &Provider, error: LlmApiError) -> ModelCallError {
        provider_failure(self.route, &provider.0, error)
    }

    /// An `error` object inside a successful answer, which means the same as one that
    /// comes with its own status.
    pub(super) fn reported_failure(&self, provider: &Provider, error: &Value) -> ModelCallError {
        reported_failure(self.route, &provider.0, error)
    }
}

/// Why a request to a provider failed, for adapters outside of this module as well.
pub fn provider_failure(
    route: &ModelRoute,
    provider: &ResolvedModelProvider,
    error: LlmApiError,
) -> ModelCallError {
    let name = &route.provider_id;
    let retryable = error.retryable();
    let retry_after = error.retry_after().filter(|_| retryable);
    let (kind, message) = match &error {
        LlmApiError::HttpStatus(error) => turned_down(route, error),
        LlmApiError::Decode(error) => match reported(error.raw.as_deref()) {
            Some(error) => return reported_failure(route, provider, &error),
            None => (
                ModelCallErrorKind::InvalidOutput,
                format!("the answer of {name} can't be read: {}", error.message),
            ),
        },
        // It would take as long again, and the provider charges for both.
        LlmApiError::Transport(error) if error.answer_timed_out => {
            return ModelCallError::new(
                ModelCallErrorKind::Unavailable,
                format!(
                    "{} did not answer in time. Ask for less at once",
                    route.model
                ),
            );
        }
        LlmApiError::Transport(error) => (
            ModelCallErrorKind::Unavailable,
            format!("{name} can't be reached: {}", error.message),
        ),
        other => (
            ModelCallErrorKind::Unavailable,
            format!("{name} can't be called: {other}"),
        ),
    };
    ModelCallError {
        retryable,
        retry_after,
        ..ModelCallError::new(kind, cleaned(provider, message))
    }
}

fn reported_failure(
    route: &ModelRoute,
    provider: &ResolvedModelProvider,
    error: &Value,
) -> ModelCallError {
    let failure = ProviderHttpError::reported(&route.api_kind, error);
    let (kind, message) = turned_down(route, &failure);
    ModelCallError {
        retryable: failure.retryable,
        ..ModelCallError::new(kind, cleaned(provider, message))
    }
}

fn turned_down(route: &ModelRoute, error: &ProviderHttpError) -> (ModelCallErrorKind, String) {
    use ModelCallErrorKind::{InvalidRequest, Refused, Unavailable};
    use ProviderFailureKind as Failure;
    let name = &route.provider_id;
    let model = &route.model;
    let body = error.raw_json.as_ref().map(|body| &body["error"]);
    let metadata = body.map(|error| &error["metadata"]);
    let detail = detail(error);
    // A moderated or empty image generation, as OpenRouter reports it, or a code that
    // says so where the message doesn't.
    let blocked = metadata.is_some_and(|metadata| {
        metadata["reasons"].is_array() || metadata["finish_reason"].is_string()
    }) || error
        .error_code
        .as_deref()
        .is_some_and(|code| code.contains("content_policy") || code.contains("moderation"));
    match error.kind {
        _ if blocked && error.status < 500 => {
            (Refused, format!("{model} refused the request: {detail}"))
        }
        Failure::ContentFilter => (Refused, format!("{model} refused the request: {detail}")),
        // The text can contain a part of the key, and the caller can't fix it.
        Failure::Authentication => (
            Unavailable,
            format!("{name} does not accept its credentials; they have to be set again"),
        ),
        Failure::AccessDenied | Failure::QuotaExceeded => {
            (Unavailable, format!("{name} denies access: {detail}"))
        }
        Failure::NotFound => (
            InvalidRequest,
            format!("{name} can't serve {model}: {detail}"),
        ),
        Failure::RateLimit => (
            Unavailable,
            format!("{name} limits its requests right now: {detail}"),
        ),
        // Only a real answer has a status that is worth telling.
        Failure::Server | Failure::Timeout | Failure::Network if error.raw_text.is_none() => {
            (Unavailable, format!("{name} failed: {detail}"))
        }
        Failure::Server | Failure::Timeout | Failure::Network => (
            Unavailable,
            format!("{name} failed with status {}: {detail}", error.status),
        ),
        // Out of credit.
        Failure::Other if error.status == 402 => {
            (Unavailable, format!("{name} denies access: {detail}"))
        }
        Failure::InvalidRequest if detail.contains("credit balance") => {
            (Unavailable, format!("{name} denies access: {detail}"))
        }
        Failure::InvalidRequest | Failure::ContextLength | Failure::Other => (
            InvalidRequest,
            format!("{name} turned the request for {model} down: {detail}"),
        ),
    }
}

/// The provider's message, with the field and the upstream message that it leaves out.
fn detail(error: &ProviderHttpError) -> String {
    let mut detail = error.message.trim().to_owned();
    let Some(body) = error.raw_json.as_ref().map(|body| &body["error"]) else {
        return detail;
    };
    if let Some(field) = body["param"].as_str()
        && !detail.contains(field)
    {
        detail = format!("{field}: {detail}");
    }
    if let Some(upstream) = body["metadata"]["raw"].as_str() {
        let message = serde_json::from_str::<Value>(upstream)
            .ok()
            .and_then(|raw| Some(raw["error"]["message"].as_str()?.to_owned()));
        detail = format!("{detail}: {}", message.as_deref().unwrap_or(upstream));
    }
    detail
}

/// The `error` object that came instead of an answer.
fn reported(raw: Option<&str>) -> Option<Value> {
    let mut body: Value = serde_json::from_str(raw?).ok()?;
    body.get_mut("error")
        .map(Value::take)
        .filter(Value::is_object)
}

/// Bounded, and without the credential, should a provider ever echo it.
fn cleaned(provider: &ResolvedModelProvider, message: String) -> String {
    let message = match &provider.auth {
        Some(auth) if !auth.value.expose().is_empty() => {
            message.replace(auth.value.expose(), "<redacted>")
        }
        _ => message,
    };
    match message.char_indices().nth(MAX_DETAIL_CHARS) {
        Some((end, _)) => format!("{}...", &message[..end]),
        None => message,
    }
}
