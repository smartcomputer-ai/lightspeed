//! Read one streamed Anthropic Messages call. Text and thinking deltas go to
//! the draft preview; the committed message is the one the client assembles
//! from the whole stream, the same native message a non-streamed request
//! returns, so it takes the normal adapter path unchanged.
//!
//! The message is complete only at `message_stop`. A stream that ends or
//! breaks off before it fails as a retryable stream error, the same
//! disposition as a non-streamed request whose connection drops, so the
//! attempt is retried as a whole. A mid-stream `error` event keeps the retry
//! disposition of its error type. There is no non-streaming fallback.
use harness::storage::DraftItemKind;
use llm_clients::{ApiResponse, LlmApiError, StreamError, anthropic::messages as am};

use crate::draft_preview::DraftPreview;

/// `call` numbers the provider calls of one generation, which grows past one
/// when the provider pauses a server-tool turn and the adapter continues it.
pub(super) async fn collect(
    mut stream: am::MessageStream,
    mut accumulator: am::MessageAccumulator,
    call: usize,
    preview: &mut DraftPreview,
) -> Result<ApiResponse<am::Message>, LlmApiError> {
    loop {
        let Some(event) = stream.next_event().await? else {
            return Err(
                StreamError::new("Anthropic stream ended before message_stop", true).into(),
            );
        };
        if let Some((index, kind, delta)) = preview_delta(&event.parsed) {
            preview.push(&item_id(call, index), kind, delta);
        }
        if let Some(message) = accumulator.push(&event)? {
            return Ok(message);
        }
    }
}

/// The visible text one event adds to a content block. Thinking deltas carry
/// what the request's thinking display lets through; an omitted display
/// streams none.
fn preview_delta(event: &am::StreamEvent) -> Option<(u64, DraftItemKind, &str)> {
    if event.r#type != "content_block_delta" {
        return None;
    }
    let index = event.index?;
    let delta = event.delta.as_ref()?;
    let (kind, text) = match delta.r#type.as_str() {
        "text_delta" => (DraftItemKind::Assistant, delta.text.as_deref()?),
        "thinking_delta" => (DraftItemKind::Reasoning, delta.thinking.as_deref()?),
        _ => return None,
    };
    Some((index, kind, text))
}

/// Content block indices restart with every call of the generation.
fn item_id(call: usize, index: u64) -> String {
    format!("call-{call}-block-{index}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn event(value: serde_json::Value) -> am::StreamEvent {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn text_and_thinking_deltas_are_previewed() {
        let text = event(json!({"type": "content_block_delta", "index": 1,
            "delta": {"type": "text_delta", "text": "Hé"}}));
        assert_eq!(
            preview_delta(&text),
            Some((1, DraftItemKind::Assistant, "Hé"))
        );
        let thinking = event(json!({"type": "content_block_delta", "index": 0,
            "delta": {"type": "thinking_delta", "thinking": "why"}}));
        assert_eq!(
            preview_delta(&thinking),
            Some((0, DraftItemKind::Reasoning, "why"))
        );
    }

    #[test]
    fn signatures_tool_input_and_lifecycle_events_are_not_previewed() {
        for value in [
            json!({"type": "content_block_delta", "index": 0,
                "delta": {"type": "signature_delta", "signature": "sig"}}),
            json!({"type": "content_block_delta", "index": 2,
                "delta": {"type": "input_json_delta", "partial_json": "{\"a\":"}}),
            json!({"type": "content_block_start", "index": 1,
                "content_block": {"type": "text", "text": ""}}),
            json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}}),
            json!({"type": "ping"}),
        ] {
            assert_eq!(preview_delta(&event(value.clone())), None, "{value}");
        }
    }

    #[test]
    fn item_ids_stay_distinct_across_continued_calls() {
        assert_ne!(item_id(0, 1), item_id(1, 1));
        assert_ne!(item_id(0, 11), item_id(1, 1));
    }
}
