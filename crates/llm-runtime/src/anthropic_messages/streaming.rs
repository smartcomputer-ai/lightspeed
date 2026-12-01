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
    let mut items = BlockItems::default();
    loop {
        let Some(event) = stream.next_event().await? else {
            return Err(
                StreamError::new("Anthropic stream ended before message_stop", true).into(),
            );
        };
        items.observe(&event.parsed);
        if let Some((index, kind, delta)) = preview_delta(&event.parsed) {
            preview.push(&item_id(call, items.item(index)), kind, delta);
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

/// Which preview item each content block of one call writes to. A run of
/// adjacent text blocks, which citations split one answer into, previews as
/// one item, as the committed message joins it into one assistant message;
/// every other block is its own item.
#[derive(Debug, Default)]
struct BlockItems {
    /// The first block of each text run, by the run's later blocks.
    runs: std::collections::HashMap<u64, u64>,
    /// The text block that started most recently, while its run continues.
    open_run: Option<(u64, u64)>,
}

impl BlockItems {
    fn observe(&mut self, event: &am::StreamEvent) {
        if event.r#type != "content_block_start" {
            return;
        }
        let Some(index) = event.index else {
            return;
        };
        let text = event
            .content_block
            .as_ref()
            .is_some_and(|block| block.r#type == "text");
        self.open_run = match self.open_run {
            Some((first, last)) if text && index == last + 1 => {
                self.runs.insert(index, first);
                Some((first, index))
            }
            _ if text => Some((index, index)),
            _ => None,
        };
    }

    /// The block index that names the preview item of `index`.
    fn item(&self, index: u64) -> u64 {
        self.runs.get(&index).copied().unwrap_or(index)
    }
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
    fn a_run_of_cited_text_blocks_previews_as_one_item() {
        let start = |index: u64, kind: &str| {
            event(json!({"type": "content_block_start", "index": index,
                "content_block": {"type": kind, "text": ""}}))
        };
        let mut items = BlockItems::default();
        for (index, kind) in [
            (0, "thinking"),
            (1, "text"),
            (2, "text"),
            (3, "text"),
            (4, "server_tool_use"),
            (5, "text"),
            (6, "text"),
        ] {
            items.observe(&start(index, kind));
        }
        let previewed: Vec<_> = (0..7).map(|index| items.item(index)).collect();
        assert_eq!(previewed, [0, 1, 1, 1, 4, 5, 5]);
    }

    #[test]
    fn item_ids_stay_distinct_across_continued_calls() {
        assert_ne!(item_id(0, 1), item_id(1, 1));
        assert_ne!(item_id(0, 11), item_id(1, 1));
    }
}
