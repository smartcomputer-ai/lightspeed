//! Read a streamed Responses generation. Visible text and reasoning-summary
//! deltas go to the draft preview; the terminal response takes the normal
//! adapter path, including native items, citations and usage.
//!
//! A stream that ends before its terminal event fails as a retryable stream
//! error, the same disposition as a dropped non-streamed request, so the
//! attempt is retried as a whole. There is no non-streaming fallback.
use std::collections::HashMap;

use harness::storage::DraftItemKind;
use llm_clients::{
    ApiResponse, HeaderSnapshot, LlmApiError, ProviderHttpError, StreamError,
    openai::responses as oai,
};

use crate::draft_preview::DraftPreview;

/// Separates reasoning summary parts, as the committed reasoning's display
/// text joins them.
const SUMMARY_PART_SEPARATOR: &str = "\n";

fn transient(code: &str) -> bool {
    llm_clients::openai::is_transient_error_code(&serde_json::Value::from(code))
}

/// A mid-stream `error` event. It carries the error object a non-streamed
/// request gets with its HTTP error status, so it is classified the same way:
/// an `invalid_request_error`, such as an image the provider cannot decode,
/// is the provider refusing the request, as a 400 would be. Otherwise its
/// code, at the top level or in a nested error object, decides whether the
/// request may be retried.
fn error_event(event: oai::StreamEvent, status: u16, headers: &HeaderSnapshot) -> LlmApiError {
    let text = |key: &str| {
        event
            .extra
            .get(key)
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
    };
    let error_code = event
        .error
        .as_ref()
        .and_then(|error| error.code.clone())
        .or_else(|| text("code"));
    let error_type = event.error.as_ref().and_then(|error| error.r#type.clone());
    let message = event
        .error
        .and_then(|error| error.message)
        .or_else(|| text("message"))
        .unwrap_or_else(|| "Responses stream failed without a terminal response".into());
    if error_type.as_deref() == Some(INVALID_REQUEST_ERROR) {
        // The status a non-streamed request gets for this error type.
        let kind = llm_clients::error::classify_status(
            400,
            error_code.as_deref(),
            error_type.as_deref(),
            Some(&message),
        );
        if kind.rejects_request() {
            return ProviderHttpError {
                api_kind: oai::API_KIND.to_owned(),
                status,
                kind,
                message,
                error_code,
                error_type,
                retryable: false,
                retry_after: None,
                raw_json: None,
                raw_text: None,
                headers: headers.clone(),
            }
            .into();
        }
    }
    let code = error_code.or(error_type);
    StreamError::new(message, code.as_deref().is_some_and(transient)).into()
}

const INVALID_REQUEST_ERROR: &str = "invalid_request_error";

/// A failed response the same request may retry, such as one that failed
/// with a server error or a rate limit, keeps that disposition after the
/// response started, as the other providers' streams do.
fn retryable_failure(response: &oai::Response) -> Option<StreamError> {
    let error = response
        .error
        .as_ref()
        .filter(|_| matches!(response.status, Some(oai::ResponseStatus::Failed)))?;
    error.code.as_deref().filter(|code| transient(code))?;
    Some(StreamError::new(
        error
            .message
            .clone()
            .unwrap_or_else(|| "Responses generation failed".into()),
        true,
    ))
}

pub(super) async fn collect(
    mut stream: oai::ResponseStream,
    status: u16,
    headers: HeaderSnapshot,
    preview: &mut DraftPreview,
) -> Result<ApiResponse<oai::Response>, LlmApiError> {
    let mut summary_parts = HashMap::<String, u64>::new();
    loop {
        let Some(frame) = stream.next_event().await? else {
            return Err(StreamError::new(
                "Responses stream ended before a terminal response",
                true,
            )
            .into());
        };
        let event = frame.parsed;
        if event.is_terminal() {
            let Some(response) = event.response else {
                return Err(error_event(event, status, &headers));
            };
            if let Some(error) = retryable_failure(&response) {
                return Err(error.into());
            }
            let raw_json = frame
                .raw_json
                .and_then(|mut json| json.get_mut("response").map(serde_json::Value::take))
                .ok_or_else(|| StreamError::new("missing native terminal response", false))?;
            return Ok(ApiResponse {
                parsed: response,
                raw_json,
                status,
                headers,
            });
        }
        let kind = match event.r#type.as_str() {
            "response.output_text.delta" | "response.refusal.delta" => DraftItemKind::Assistant,
            "response.reasoning_summary_text.delta" => DraftItemKind::Reasoning,
            _ => continue,
        };
        let (Some(id), Some(delta)) = (event.item_id, event.delta) else {
            continue;
        };
        if kind == DraftItemKind::Reasoning
            && let Some(part) = event
                .extra
                .get("summary_index")
                .and_then(serde_json::Value::as_u64)
        {
            match summary_parts.insert(id.clone(), part) {
                Some(previous) if previous != part => {
                    preview.push(&id, kind, SUMMARY_PART_SEPARATOR);
                }
                _ => {}
            }
        }
        preview.push(&id, kind, &delta);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn event(value: serde_json::Value) -> oai::StreamEvent {
        serde_json::from_value(value).unwrap()
    }

    fn error_event(event: oai::StreamEvent) -> LlmApiError {
        super::error_event(event, 200, &HeaderSnapshot::default())
    }

    #[test]
    fn a_mid_stream_error_keeps_the_disposition_of_its_code() {
        let transient = error_event(event(json!({"type": "error", "code": "server_error",
            "message": "upstream failed", "sequence_number": 4})));
        assert_eq!(transient, StreamError::new("upstream failed", true).into());
        let nested = error_event(event(json!({"type": "error",
            "error": {"type": "rate_limit_exceeded", "message": "slow down"}})));
        assert!(nested.retryable());
        let invalid = error_event(event(json!({"type": "error",
            "code": "invalid_prompt", "message": "no"})));
        assert!(!invalid.retryable() && invalid.request_rejection().is_none());
    }

    #[test]
    fn a_mid_stream_invalid_request_is_a_request_rejection() {
        // What the provider streams for an image it cannot decode.
        let message = "input_image image_url could not parse image: Format error decoding Png";
        let error = error_event(event(json!({"type": "error", "error": {
            "message": message, "type": "invalid_request_error", "param": null, "code": null}})));
        let rejection = error.request_rejection().expect("a request rejection");
        assert_eq!(
            (rejection.kind, rejection.message.as_str()),
            (llm_clients::ProviderFailureKind::InvalidRequest, message)
        );
        assert!(!error.retryable());
        let too_long = error_event(event(json!({"type": "error", "error": {
            "message": "too long", "type": "invalid_request_error",
            "code": "context_length_exceeded"}})));
        assert_eq!(
            too_long.request_rejection().map(|r| r.kind),
            Some(llm_clients::ProviderFailureKind::ContextLength)
        );
    }

    #[test]
    fn only_a_response_that_failed_transiently_is_retried() {
        let response = |status: &str, code: &str| -> oai::Response {
            serde_json::from_value(json!({"id": "r", "status": status,
                "error": {"code": code, "message": "failed"}, "output": []}))
            .unwrap()
        };
        assert_eq!(
            retryable_failure(&response("failed", "server_error")),
            Some(StreamError::new("failed", true))
        );
        assert_eq!(
            retryable_failure(&response("failed", "invalid_image")),
            None
        );
        assert_eq!(
            retryable_failure(&response("completed", "server_error")),
            None
        );
    }
}
