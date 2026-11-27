//! Retain only visible text while the provider generates. The terminal response
//! takes the normal adapter path, including native items, citations and usage.
use std::{collections::BTreeMap, time::Duration};

use harness::{
    LlmGenerationRequest,
    storage::{DraftBlock, DraftItemKind, DraftSource, SessionDraftStore},
};
use llm_clients::{
    ApiResponse, HeaderSnapshot, LlmApiError, StreamError, openai::responses as oai,
};
use tokio::time::{Instant, sleep_until};

const FLUSH_INTERVAL: Duration = Duration::from_millis(250);
const FLUSH_BYTES: usize = 64 * 1024;

struct PendingItem {
    kind: DraftItemKind,
    offset: u64,
    text: String,
}

pub(super) async fn collect(
    mut stream: oai::ResponseStream,
    status: u16,
    headers: HeaderSnapshot,
    mut store: Option<&dyn SessionDraftStore>,
    request: &LlmGenerationRequest,
    source: &DraftSource,
) -> Result<ApiResponse<oai::Response>, LlmApiError> {
    let mut items = BTreeMap::<(u64, String), PendingItem>::new();
    let mut pending_bytes = 0;
    let mut deadline = Instant::now() + FLUSH_INTERVAL;
    loop {
        if pending_bytes >= FLUSH_BYTES || (pending_bytes > 0 && Instant::now() >= deadline) {
            for ((_, id), item) in &mut items {
                let Some(writer) = store else {
                    break;
                };
                if item.text.is_empty() {
                    continue;
                }
                let text = std::mem::take(&mut item.text);
                let len = text.len() as u64;
                let block = DraftBlock {
                    item_id: id.clone(),
                    kind: item.kind,
                    offset: item.offset,
                    text,
                };
                if let Err(error) = writer
                    .append_draft(&request.session_id, source, block)
                    .await
                {
                    // The provider is already executing. A preview failure must
                    // never start a second paid generation.
                    tracing::warn!(%error, session = %request.session_id, "could not publish generation draft");
                    store = None;
                    break;
                }
                item.offset += len;
            }
            pending_bytes = 0;
        }
        let incoming = tokio::select! {
            incoming = stream.next_event() => incoming?,
            () = sleep_until(deadline), if pending_bytes != 0 => continue,
        };
        let Some(frame) = incoming else {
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
        if store.is_none() {
            continue;
        }
        let kind = match event.r#type.as_str() {
            "response.output_text.delta" | "response.refusal.delta" => DraftItemKind::Assistant,
            "response.reasoning_summary_text.delta" => DraftItemKind::Reasoning,
            _ => continue,
        };
        let (Some(id), Some(delta)) = (event.item_id, event.delta) else {
            continue;
        };
        if delta.is_empty() {
            continue;
        }
        if pending_bytes == 0 {
            deadline = Instant::now() + FLUSH_INTERVAL;
        }
        pending_bytes += delta.len();
        items
            .entry((event.output_index.unwrap_or(0), id))
            .or_insert_with(|| PendingItem {
                kind,
                offset: 0,
                text: String::new(),
            })
            .text
            .push_str(&delta);
    }
}
