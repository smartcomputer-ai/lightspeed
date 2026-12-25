//! Read one streamed Chat Completions generation. Content, refusal and
//! reasoning deltas of the first choice, the only one the adapter commits, go
//! to the draft preview; the committed completion is the one the client
//! assembles from the whole stream, the same native completion a
//! non-streamed request returns, so it takes the normal adapter path.
//!
//! Chat Completions has no terminal response event. The completion is
//! complete when the stream ends cleanly after every choice reported its
//! finish reason. A stream that ends earlier or breaks off fails as a
//! retryable stream error, the same disposition as a non-streamed request
//! whose connection drops, so the attempt is retried as a whole. There is no
//! non-streaming fallback.
use harness::storage::DraftItemKind;
use llm_clients::{ApiResponse, LlmApiError, openai::completions as oai_c};

use crate::draft_preview::DraftPreview;

const MESSAGE_ITEM_ID: &str = "message";
const REASONING_ITEM_ID: &str = "reasoning";

pub(super) async fn collect(
    mut stream: oai_c::CompletionStream,
    mut accumulator: oai_c::CompletionAccumulator,
    preview: &mut DraftPreview,
) -> Result<ApiResponse<oai_c::Completion>, LlmApiError> {
    while let Some(chunk) = stream.next_chunk().await? {
        accumulator.push(&chunk)?;
        for (item_id, kind, delta) in preview_deltas(&chunk.parsed) {
            preview.push(item_id, kind, delta);
        }
    }
    let completion = accumulator.finish()?;
    if completion.parsed.usage.is_none() {
        // Usage arrives only in a chunk the request asks for. An endpoint
        // that ignores the request reports none, and accounting undercounts.
        tracing::warn!(
            model = completion.parsed.model.as_deref().unwrap_or_default(),
            "Chat Completions stream ended without reporting usage"
        );
    }
    Ok(completion)
}

/// The visible text one chunk adds. Reasoning prefers DeepSeek's
/// `reasoning_content` over OpenRouter's `reasoning`, as the committed
/// reasoning's display text does; OpenRouter's structured
/// `reasoning_details` repeat that text and are not previewed.
fn preview_deltas(
    chunk: &oai_c::CompletionChunk,
) -> impl Iterator<Item = (&'static str, DraftItemKind, &str)> {
    let delta = chunk
        .choices
        .iter()
        .find(|choice| choice.index == 0)
        .and_then(|choice| choice.delta.as_ref());
    let text = |key: &str| {
        delta
            .and_then(|delta| delta.extra.get(key))
            .and_then(serde_json::Value::as_str)
            .filter(|text| !text.is_empty())
    };
    let reasoning = text("reasoning_content").or_else(|| text("reasoning"));
    let content = delta.and_then(|delta| delta.content.as_deref());
    let refusal = text("refusal");
    [
        reasoning.map(|text| (REASONING_ITEM_ID, DraftItemKind::Reasoning, text)),
        content.map(|text| (MESSAGE_ITEM_ID, DraftItemKind::Assistant, text)),
        refusal.map(|text| (MESSAGE_ITEM_ID, DraftItemKind::Assistant, text)),
    ]
    .into_iter()
    .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn deltas(chunk: serde_json::Value) -> Vec<(&'static str, DraftItemKind, String)> {
        let chunk: oai_c::CompletionChunk = serde_json::from_value(chunk).unwrap();
        preview_deltas(&chunk)
            .map(|(item, kind, text)| (item, kind, text.to_owned()))
            .collect()
    }

    #[test]
    fn content_and_reasoning_of_the_first_choice_are_previewed() {
        assert_eq!(
            deltas(json!({"id": "c", "choices": [{"index": 0, "delta": {
                "content": "Hé", "reasoning_content": "why", "reasoning": "dup"
            }}]})),
            vec![
                (
                    REASONING_ITEM_ID,
                    DraftItemKind::Reasoning,
                    "why".to_owned()
                ),
                (MESSAGE_ITEM_ID, DraftItemKind::Assistant, "Hé".to_owned()),
            ]
        );
        assert_eq!(
            deltas(json!({"id": "c", "choices": [{"index": 0, "delta": {
                "reasoning": "openrouter", "reasoning_details": [{"type": "reasoning.text"}]
            }}]})),
            vec![(
                REASONING_ITEM_ID,
                DraftItemKind::Reasoning,
                "openrouter".to_owned()
            )]
        );
        assert_eq!(
            deltas(json!({"id": "c", "choices": [{"index": 0, "delta": {"refusal": "no"}}]})),
            vec![(MESSAGE_ITEM_ID, DraftItemKind::Assistant, "no".to_owned())]
        );
    }

    #[test]
    fn other_choices_tool_calls_and_usage_are_not_previewed() {
        for chunk in [
            json!({"id": "c", "choices": [{"index": 1, "delta": {"content": "other"}}]}),
            json!({"id": "c", "choices": [{"index": 0, "delta": {"tool_calls": [
                {"index": 0, "function": {"arguments": "{}"}}
            ]}}]}),
            json!({"id": "c", "choices": [], "usage": {"prompt_tokens": 1,
                "completion_tokens": 1, "total_tokens": 2}}),
        ] {
            assert!(deltas(chunk.clone()).is_empty(), "{chunk}");
        }
    }
}
