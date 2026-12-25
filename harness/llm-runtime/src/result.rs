use std::collections::BTreeMap;

use harness::{
    BlobRef, ContextEntryId, LlmFinish, LlmGenerationFacts, LlmGenerationRequest,
    LlmGenerationResult, LlmGenerationStatus, LlmUsage, RunId, TurnId, storage::BlobStore,
};
use serde::Serialize;

use crate::{
    blob_io::put_json,
    error::{LlmAdapterError, LlmAdapterResult},
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LlmGenerationExecution {
    pub result: LlmGenerationResult,
    /// The raw provider request and response, stored only when the adapter
    /// runs with debug dumps enabled. Nothing durable references them, so
    /// they live exactly one collection grace period.
    pub debug_dumps: Option<LlmDebugDumps>,
}

/// Refs of one generation's raw provider exchange. The request is the
/// redacted form: resolved credentials never reach the store.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LlmDebugDumps {
    pub provider_request_ref: BlobRef,
    pub raw_response_ref: BlobRef,
}

/// Capture the outgoing request for a debug dump before it is consumed by
/// the transport. Costs nothing when dumps are off.
pub(crate) fn debug_dump_request<T>(
    enabled: bool,
    request: &T,
) -> LlmAdapterResult<Option<serde_json::Value>>
where
    T: Serialize + ?Sized,
{
    if !enabled {
        return Ok(None);
    }
    serde_json::to_value(request).map(Some).map_err(|error| {
        LlmAdapterError::InvalidProviderRequest {
            message: format!("failed to encode provider request dump: {error}"),
        }
    })
}

/// Store the captured request and the raw response as unrooted blobs and log
/// their refs against the session, run, and turn they belong to.
pub(crate) async fn store_debug_dumps(
    blobs: &dyn BlobStore,
    request_dump: Option<serde_json::Value>,
    raw_response: &serde_json::Value,
    generation: &LlmGenerationRequest,
    provider: &'static str,
) -> LlmAdapterResult<Option<LlmDebugDumps>> {
    let Some(request_dump) = request_dump else {
        return Ok(None);
    };
    let provider_request_ref = put_json(blobs, &request_dump).await?;
    let raw_response_ref = put_json(blobs, raw_response).await?;
    tracing::debug!(
        target: "llm_runtime",
        provider,
        session_id = %generation.session_id,
        run_id = %generation.run_id,
        turn_id = %generation.turn_id,
        %provider_request_ref,
        %raw_response_ref,
        "stored LLM debug dumps"
    );
    Ok(Some(LlmDebugDumps {
        provider_request_ref,
        raw_response_ref,
    }))
}

/// Ends a generation whose response could not be read as an ordinary failed
/// result, in the worker's provider-error blob layout. The provider already
/// served it, so its usage is kept and the caller can still store the debug
/// dump. Nothing from the response reaches context: it could not be read
/// whole, and what it did hold may not replay. Any other outcome passes through.
pub(crate) async fn fail_on_invalid_response(
    parsed: LlmAdapterResult<LlmGenerationResult>,
    blobs: &dyn BlobStore,
    request: &LlmGenerationRequest,
    response_id: &str,
    usage: Option<LlmUsage>,
) -> LlmAdapterResult<LlmGenerationResult> {
    let error = match parsed {
        Err(error @ LlmAdapterError::InvalidProviderResponse { .. }) => error,
        other => return other,
    };
    tracing::warn!(
        target: "llm_runtime",
        session_id = %request.session_id,
        run_id = %request.run_id,
        turn_id = %request.turn_id,
        response_id,
        %error,
        "provider response could not be read"
    );
    let failure_ref = crate::blob_io::put_text(
        blobs,
        format!(
            "core agent LLM generation failed\nrun_id={}\nturn_id={}\nerror={error}\n",
            request.run_id, request.turn_id
        ),
    )
    .await?;
    let mut result = failed_generation_result(request.run_id, request.turn_id);
    result.failure_ref = Some(failure_ref);
    result.facts.provider_response_id = Some(response_id.to_owned());
    result.facts.usage = usage;
    Ok(result)
}

pub fn failed_generation_result(run_id: RunId, turn_id: TurnId) -> LlmGenerationResult {
    LlmGenerationResult {
        run_id,
        turn_id,
        status: LlmGenerationStatus::Failed,
        failure_ref: None,
        rejected_entry_ids: Vec::new(),
        context_entries: Vec::new(),
        facts: LlmGenerationFacts {
            duration_ms: None,
            provider_response_id: None,
            finish: LlmFinish::Failed,
            usage: None,
            tool_calls: Vec::new(),
            approval_requests: Vec::new(),
            context_token_estimate: None,
        },
    }
}

/// Failure text for a turn the provider cut off at its output cap, in the
/// worker's provider-error blob layout so clients render it like any other
/// model failure. `cap` is the cap the request carried (`None` when the
/// provider applied its own maximum).
pub fn truncation_failure_text(
    run_id: RunId,
    turn_id: TurnId,
    provider: &str,
    response_id: &str,
    cap: Option<u64>,
    output_tokens: Option<u32>,
    reasoning_tokens: Option<u32>,
) -> String {
    let cap = cap
        .map(|cap| cap.to_string())
        .unwrap_or_else(|| "the model maximum".to_owned());
    let spent = match (output_tokens, reasoning_tokens) {
        (Some(output), Some(reasoning)) => {
            format!(" after {output} output tokens ({reasoning} thinking)")
        }
        (Some(output), None) => format!(" after {output} output tokens"),
        _ => String::new(),
    };
    format!(
        "core agent LLM generation failed\nrun_id={run_id}\nturn_id={turn_id}\n\
         error={provider} response {response_id} was cut off at max output tokens {cap}{spent}; \
         the partial output is kept — raise maxOutputTokens or lower reasoningEffort\n"
    )
}

/// The entries of a truncated turn that are safe and useful to keep: the
/// assistant's partial text. Tool calls have no results to replay against,
/// and thinking or provider-opaque blocks from an unfinished turn are not
/// replay-safe.
pub async fn partial_output_entries(
    blobs: &dyn BlobStore,
    entries: Vec<harness::ContextEntryInput>,
) -> LlmAdapterResult<Vec<harness::ContextEntryInput>> {
    let mut partial = Vec::new();
    for mut entry in entries {
        if !matches!(
            entry.kind,
            harness::ContextEntryKind::Message {
                role: harness::ContextMessageRole::Assistant
            }
        ) {
            continue;
        }
        if entry.content.media_type.as_deref() == Some("application/json") {
            let raw = crate::blob_io::read_json(blobs, &entry.content.content_ref).await?;
            let text = match entry.content.provider_kind.as_deref() {
                Some(llm_clients::content::ANTHROPIC_MESSAGES_TEXT_BLOCKS_PROVIDER_KIND) => {
                    llm_clients::content::anthropic_text_blocks(&raw)
                }
                Some(llm_clients::content::OPENAI_RESPONSES_MESSAGE_PROVIDER_KIND) => {
                    llm_clients::content::openai_response_message(&raw)
                }
                Some(llm_clients::content::OPENAI_COMPLETIONS_MESSAGE_PROVIDER_KIND) => {
                    llm_clients::content::openai_completion_message(&raw)
                }
                _ => None,
            }
            .ok_or_else(|| LlmAdapterError::InvalidProviderResponse {
                message: "invalid partial assistant content".to_owned(),
            })?;
            entry.content.content_ref = crate::blob_io::put_text(blobs, &text).await?;
            entry.content.media_type = Some("text/plain".to_owned());
            entry.content.provider_kind = None;
        }
        partial.push(entry);
    }
    Ok(partial)
}

/// Where each context entry was lowered in a provider request: the index of
/// the message or input item that carries it.
pub(crate) type RequestPositions = Vec<(ContextEntryId, usize)>;

/// How a provider writes an index into a request array when its rejection
/// cites one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PositionForm {
    /// `messages.3`
    Dotted,
    /// `messages[3]`
    Bracketed,
    /// `messages.[3]`
    DottedBracket,
}

/// The indexes into the request array `field` that `text` cites, in the forms
/// the provider is known to write, first mention first.
///
/// Only a whole path segment counts: `field` must start a path (`messages[3]`,
/// or `$.messages[3]` from the root), so neither `user_messages[3]` nor
/// `tools.0.messages.3` is read, and a dotted index must end its segment, so
/// `messages.3rd` is not read either. Text that names the array without an
/// index, or in a form the provider does not use, cites nothing. Nothing here
/// infers a position from prose.
pub(crate) fn cited_positions(text: &str, field: &str, forms: &[PositionForm]) -> Vec<usize> {
    let mut cited = Vec::new();
    for (start, _) in text.match_indices(field) {
        let before = &text[..start];
        let starts_a_path = match before.chars().next_back() {
            None => true,
            Some('.') => before.ends_with("$."),
            Some(before) => !before.is_alphanumeric() && before != '_',
        };
        if !starts_a_path {
            continue;
        }
        let rest = &text[start + field.len()..];
        let index = forms.iter().find_map(|form| match form {
            PositionForm::Dotted => rest.strip_prefix('.').and_then(|rest| {
                let (index, after) = leading_index(rest)?;
                let ends_its_segment = after
                    .chars()
                    .next()
                    .is_none_or(|next| !next.is_alphanumeric() && next != '_');
                ends_its_segment.then_some(index)
            }),
            PositionForm::Bracketed => bracketed_index(rest),
            PositionForm::DottedBracket => rest.strip_prefix('.').and_then(bracketed_index),
        });
        if let Some(index) = index
            && !cited.contains(&index)
        {
            cited.push(index);
        }
    }
    cited
}

/// `[12]…` as 12.
fn bracketed_index(text: &str) -> Option<usize> {
    let (index, after) = leading_index(text.strip_prefix('[')?)?;
    after.starts_with(']').then_some(index)
}

/// The decimal number `text` starts with, and what follows it.
fn leading_index(text: &str) -> Option<(usize, &str)> {
    let digits = text
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(text.len());
    let index = text[..digits].parse().ok()?;
    Some((index, &text[digits..]))
}

/// The context entries lowered at the cited request positions, in context
/// order. An adapter may merge several entries into one provider message, and
/// a rejection that cites the message is about all of them.
pub(crate) fn entries_at_positions(
    positions: &[(ContextEntryId, usize)],
    cited: &[usize],
) -> Vec<ContextEntryId> {
    let mut entries = Vec::new();
    for (entry_id, index) in positions {
        if cited.contains(index) && !entries.contains(entry_id) {
            entries.push(*entry_id);
        }
    }
    entries
}

/// Log, beside a provider's rejection, which entries each request position
/// holds and which of them the rejection cites. Provider messages cite request
/// positions (`messages.3.content.1`), not entry IDs, and only the adapter
/// knows how entries were merged into provider messages. The whole mapping is
/// a log line rather than durable state because its shape is provider-specific;
/// the cited entries alone travel on with the rejection, as plain entry IDs.
pub(crate) fn log_request_rejection(
    request: &LlmGenerationRequest,
    field: &str,
    positions: &[(ContextEntryId, usize)],
    cited: &[ContextEntryId],
    message: &str,
) {
    let positions = format_request_positions(field, positions);
    tracing::warn!(
        session_id = %request.session_id,
        run_id = %request.run_id,
        turn_id = %request.turn_id,
        model = %request.request.model.model,
        provider_message = message,
        entry_positions = %positions,
        cited_entry_ids = %join_entry_ids(cited),
        "provider rejected the request"
    );
}

fn join_entry_ids(entry_ids: &[ContextEntryId]) -> String {
    entry_ids
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(",")
}

/// Log the entries of a request this runtime refused to send because of the
/// input its run brought. Any other error is not logged here.
pub(crate) fn log_input_rejection(request: &LlmGenerationRequest, error: &LlmAdapterError) {
    let LlmAdapterError::InputRejected { entry_ids, message } = error else {
        return;
    };
    tracing::warn!(
        session_id = %request.session_id,
        run_id = %request.run_id,
        turn_id = %request.turn_id,
        model = %request.request.model.model,
        rejection = message,
        entry_ids = %join_entry_ids(entry_ids),
        "refused to send the run's input"
    );
}

/// `messages.0=[1,2] messages.1=[3]`: the entry IDs each position holds.
fn format_request_positions(field: &str, positions: &[(ContextEntryId, usize)]) -> String {
    let mut by_position = BTreeMap::<usize, Vec<String>>::new();
    for (entry_id, index) in positions {
        by_position
            .entry(*index)
            .or_default()
            .push(entry_id.to_string());
    }
    by_position
        .into_iter()
        .map(|(index, entries)| format!("{field}.{index}=[{}]", entries.join(",")))
        .collect::<Vec<_>>()
        .join(" ")
}

/// A provider's `400` as a client hands it over: the message it parsed out of
/// `body`, and the body itself.
#[cfg(test)]
pub(crate) fn request_rejection_for_tests(
    message: &str,
    body: Option<serde_json::Value>,
) -> llm_clients::ProviderHttpError {
    llm_clients::ProviderHttpError {
        api_kind: "test".to_owned(),
        status: 400,
        kind: llm_clients::ProviderFailureKind::InvalidRequest,
        message: message.to_owned(),
        error_code: None,
        error_type: Some("invalid_request_error".to_owned()),
        retryable: false,
        retry_after: None,
        raw_json: body,
        raw_text: None,
        headers: Default::default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_positions_group_entries_by_position() {
        let positions =
            [(1, 0), (2, 0), (5, 1), (7, 3)].map(|(id, index)| (ContextEntryId::new(id), index));
        assert_eq!(
            format_request_positions("messages", &positions),
            "messages.0=[1,2] messages.1=[5] messages.3=[7]"
        );
    }

    const ALL_FORMS: &[PositionForm] = &[
        PositionForm::Dotted,
        PositionForm::Bracketed,
        PositionForm::DottedBracket,
    ];

    #[test]
    fn a_cited_position_is_read_in_each_form_a_provider_writes() {
        for (text, form, expected) in [
            ("messages.3.content.1: bad", PositionForm::Dotted, 3),
            ("messages.12: bad", PositionForm::Dotted, 12),
            ("at messages.0", PositionForm::Dotted, 0),
            ("Invalid 'messages[4].content'", PositionForm::Bracketed, 4),
            ("messages.[5].role", PositionForm::DottedBracket, 5),
            ("'$.messages[6]' is invalid", PositionForm::Bracketed, 6),
        ] {
            assert_eq!(
                cited_positions(text, "messages", &[form]),
                [expected],
                "{text}"
            );
            assert_eq!(
                cited_positions(text, "messages", ALL_FORMS),
                [expected],
                "{text}"
            );
        }
    }

    #[test]
    fn only_the_forms_asked_for_are_read() {
        assert!(cited_positions("messages[4]", "messages", &[PositionForm::Dotted]).is_empty());
        assert!(cited_positions("messages.4", "messages", &[PositionForm::Bracketed]).is_empty());
        assert!(cited_positions("messages.[4]", "messages", &[PositionForm::Bracketed]).is_empty());
        assert!(cited_positions("input[4]", "messages", ALL_FORMS).is_empty());
    }

    #[test]
    fn text_that_does_not_cite_a_whole_path_segment_cites_nothing() {
        for text in [
            "",
            "messages: at least one message is required",
            "messages.content: bad",
            "messages.3rd entry",
            "messages.3_x",
            "messages[]",
            "messages[x]",
            "messages[3",
            "messages[-1]",
            "messages.[3",
            "user_messages[3]",
            "tools.0.messages.3",
            "other[1].messages[3]",
            "$.other.messages[3]",
            "the 3 messages",
            "messages 3",
            "messages.99999999999999999999999999",
        ] {
            assert!(
                cited_positions(text, "messages", ALL_FORMS).is_empty(),
                "{text:?}"
            );
        }
    }

    #[test]
    fn every_cited_position_is_read_once_in_order_of_mention() {
        assert_eq!(
            cited_positions(
                "messages.5 must follow messages.4; messages.5.content: bad",
                "messages",
                ALL_FORMS
            ),
            [5, 4]
        );
    }

    #[test]
    fn every_entry_merged_into_a_cited_position_is_named_in_context_order() {
        let positions =
            [(1, 0), (2, 0), (5, 1), (7, 3)].map(|(id, index)| (ContextEntryId::new(id), index));
        let ids = |ids: &[u64]| {
            ids.iter()
                .copied()
                .map(ContextEntryId::new)
                .collect::<Vec<_>>()
        };
        assert_eq!(entries_at_positions(&positions, &[0]), ids(&[1, 2]));
        assert_eq!(entries_at_positions(&positions, &[3, 0]), ids(&[1, 2, 7]));
        // A position past the context is something the adapter appended itself.
        assert_eq!(entries_at_positions(&positions, &[2]), ids(&[]));
        assert_eq!(entries_at_positions(&positions, &[]), ids(&[]));
    }
}
