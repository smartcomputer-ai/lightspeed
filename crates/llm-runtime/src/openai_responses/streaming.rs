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
    ApiResponse, HeaderSnapshot, LlmApiError, StreamError, openai::responses as oai,
};

use crate::draft_preview::DraftPreview;

/// Separates reasoning summary parts, as the committed reasoning's display
/// text joins them.
const SUMMARY_PART_SEPARATOR: &str = "\n";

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
            let response = event.response.ok_or_else(|| {
                let message = event
                    .error
                    .and_then(|error| error.message)
                    .or_else(|| {
                        event
                            .extra
                            .get("message")
                            .and_then(serde_json::Value::as_str)
                            .map(str::to_owned)
                    })
                    .unwrap_or_else(|| {
                        "Responses stream failed without a terminal response".into()
                    });
                StreamError::new(message, false)
            })?;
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
