//! `model_call`: one question to another model, for a session and for its scripts.

use llm_runtime::calls::{ModelCallError, ModelRoute};
use serde_json::{Value, json};
use tools::model_call::{
    ModelCallArgs, ModelCallErrorKind, ModelCallInput, ModelCallOutput, ModelOperation,
};

use super::*;
use crate::{
    gateway::service::agent_models::model_route,
    model_calls::{MAX_ATTEMPTS, ModelCallFailure, invalid, tool_failure},
};

/// More models than this are found with `universe_list` instead of named in an error.
const MAX_NAMED_MODELS: usize = 20;
/// What arrived of an incomplete answer. A script gets its error whole or not at all.
const MAX_PARTIAL_TEXT_BYTES: usize = 64 * 1024;

impl SessionTools {
    /// One attempt. Another one follows only if it may help and there is one left.
    pub(super) async fn invoke_model_call(
        &self,
        request: &harness::ToolInvocationCallRequest,
        attempt: u32,
    ) -> Result<ToolInvocationResult, CoreAgentIoError> {
        let args: ModelCallArgs = match self.read_tool_args(&request.call).await? {
            Ok(args) => args,
            Err(failed) => return Ok(failed),
        };
        match self.ask_model(request, args).await {
            Ok(output) => self.model_answer(&request.call, &output).await,
            Err(failure) => {
                failed_attempt(
                    self.blobs.as_ref(),
                    &request.call.call_id,
                    &failure,
                    attempt,
                )
                .await
            }
        }
    }

    async fn ask_model(
        &self,
        request: &harness::ToolInvocationCallRequest,
        args: ModelCallArgs,
    ) -> Result<ModelCallOutput, ModelCallFailure> {
        let ModelCallArgs {
            model,
            operation,
            input,
            options,
        } = args;
        let route = allowed_route(&request.models_policy, &model, operation)?;
        let input = ModelCallInput::parse(operation, &input).map_err(tool_failure)?;
        let unavailable =
            |message: String| ModelCallError::new(ModelCallErrorKind::Unavailable, message);
        let model_calls = self
            .model_calls
            .as_ref()
            .ok_or_else(|| unavailable("this worker can't call models".to_owned()))?;
        model_calls
            .call_once(&route, input, &options.unwrap_or_default(), &self.blobs)
            .await
    }

    /// The session keeps the images, and the files that went to the model, as long as this result. The model has their references,
    /// but doesn't see them before it asks to.
    async fn model_answer(
        &self,
        call: &harness::ToolInvocationRequest,
        output: &ModelCallOutput,
    ) -> Result<ToolInvocationResult, CoreAgentIoError> {
        let json = serde_json::to_vec(output).map_err(io_error)?;
        let output_ref = self
            .blobs
            .put_bytes(json.clone())
            .await
            .map_err(map_blob_error)?;
        harness::storage::record_contains_edges(
            self.blob_graph.as_deref(),
            &output_ref,
            output
                .images
                .iter()
                .flatten()
                .map(|image| image.stored.blob_ref.clone())
                .chain(output.used.iter().cloned()),
        )
        .await
        .map_err(|error| io_error(format!("retain the images of a model: {error}")))?;
        let visible =
            tools::limits::projected(json, ToolLimits::default().max_model_visible_output_bytes);
        let visible_ref = self
            .blobs
            .put_bytes(visible.bytes)
            .await
            .map_err(map_blob_error)?;
        Ok(ToolInvocationResult {
            duration_ms: None,
            output_bytes: Some(visible.output_bytes),
            truncated: visible.truncated,
            call_id: call.call_id.clone(),
            status: ToolCallStatus::Succeeded,
            output_ref: Some(output_ref),
            model_visible_context_entries: vec![ToolInvocationResult::tool_result_context_entry(
                &call.call_id,
                ToolCallStatus::Succeeded,
                visible_ref,
            )],
            error_ref: None,
            effects: Vec::new(),
        })
    }
}

async fn failed_attempt(
    blobs: &dyn BlobStore,
    call_id: &harness::ToolCallId,
    failure: &ModelCallFailure,
    attempt: u32,
) -> Result<ToolInvocationResult, CoreAgentIoError> {
    match failure.retry() {
        Some(retry_after) if attempt < MAX_ATTEMPTS => Err(CoreAgentIoError::Retryable {
            message: failure.to_string(),
            retry_after,
        }),
        _ => failed_model_call(blobs, call_id, failure).await,
    }
}

/// The model reads all of it as JSON. A script gets the message and the kind of its error,
/// and all of it as the value.
async fn failed_model_call(
    blobs: &dyn BlobStore,
    call_id: &harness::ToolCallId,
    failure: &ModelCallFailure,
) -> Result<ToolInvocationResult, CoreAgentIoError> {
    let message = failure.to_string();
    let mut output = json!({ "kind": failure.kind(), "message": message });
    if let Some(text) = failure.partial_text() {
        output["text"] = Value::from(&text[..text.floor_char_boundary(MAX_PARTIAL_TEXT_BYTES)]);
    }
    let output = serde_json::to_vec(&output).map_err(io_error)?;
    let error_ref = blobs
        .put_bytes(message.into_bytes())
        .await
        .map_err(map_blob_error)?;
    let output_ref = blobs
        .put_bytes(output.clone())
        .await
        .map_err(map_blob_error)?;
    let visible =
        tools::limits::projected(output, ToolLimits::default().max_model_visible_output_bytes);
    let visible_ref = blobs
        .put_bytes(visible.bytes)
        .await
        .map_err(map_blob_error)?;
    Ok(ToolInvocationResult {
        duration_ms: None,
        output_bytes: Some(visible.output_bytes),
        truncated: visible.truncated,
        call_id: call_id.clone(),
        status: ToolCallStatus::Failed,
        output_ref: Some(output_ref),
        model_visible_context_entries: vec![ToolInvocationResult::tool_result_context_entry(
            call_id,
            ToolCallStatus::Failed,
            visible_ref,
        )],
        error_ref: Some(error_ref),
        effects: Vec::new(),
    })
}

fn allowed_route(
    models: &harness::Selection,
    id: &str,
    operation: ModelOperation,
) -> Result<ModelRoute, ModelCallError> {
    if !models.contains(id) {
        return Err(invalid(match models.listed().unwrap_or_default() {
            [] => "this agent may not call other models".to_owned(),
            named if named.len() <= MAX_NAMED_MODELS => {
                format!(
                    "this agent may not call {id}. It may call: {}",
                    named.join(", ")
                )
            }
            _ => format!(
                "this agent may not call {id}. universe_list({{\"kind\":\"model\",\"operation\":\"{operation}\"}}) shows the models that it may call"
            ),
        }));
    }
    model_route(id).ok_or_else(|| {
        invalid(format!(
            "{id} is no model ID. universe_list({{\"kind\":\"model\",\"operation\":\"{operation}\"}}) shows them"
        ))
    })
}

#[cfg(test)]
mod tests {
    use harness::Selection;

    use super::*;

    #[test]
    fn only_selected_models_are_called_and_the_error_helps() {
        let router = "openrouter/openrouter:decisions/typesafe/jev-1.16";
        let listed = Selection::Listed(vec![router.to_owned()]);
        for models in [&listed, &Selection::ALL] {
            let route = allowed_route(models, router, ModelOperation::Decide).unwrap();
            assert_eq!(route.provider_id, "openrouter");
            assert_eq!(route.api_kind, "openrouter:decisions");
            assert_eq!(route.model, "typesafe/jev-1.16");
        }
        let refused = |models: &Selection, id: &str| {
            let error = allowed_route(models, id, ModelOperation::Decide).unwrap_err();
            assert_eq!(error.kind, ModelCallErrorKind::InvalidRequest);
            assert!(!error.retryable);
            error.message
        };
        let other = "openai/openai:decisions/other";
        assert!(refused(&listed, other).contains(router));
        assert!(refused(&Selection::default(), other).contains("may not call other models"));
        let many = Selection::Listed((0..30).map(|n| format!("a/b/{n}")).collect());
        assert!(refused(&many, other).contains("universe_list"));
        for id in ["gpt-6-luna", "openai/gpt-6-luna", "openai//x"] {
            assert!(refused(&Selection::ALL, id).contains("universe_list"));
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_session_keeps_the_files_that_went_to_the_model() {
        let blobs = Arc::new(harness::storage::InMemoryBlobStore::new());
        let photo = blobs.put_bytes(b"photo".to_vec()).await.unwrap();
        let tools = SessionTools::new(
            blobs.clone(),
            Arc::new(vfs::InMemoryWorkspaceStore::default()),
        )
        .with_blob_graph(blobs.clone());
        let call = harness::ToolInvocationRequest {
            call_id: harness::ToolCallId::new("call"),
            tool_id: None,
            tool_name: harness::ToolName::new("model_call"),
            arguments_ref: harness::BlobRef::from_bytes(b"{}"),
            builtin: None,
            workflow_tool: None,
            promise_control: None,
            remote_mcp: None,
            commands: Vec::new(),
        };
        let output = ModelCallOutput {
            text: Some("A cat".to_owned()),
            used: vec![photo.clone()],
            ..Default::default()
        };
        let result = tools.model_answer(&call, &output).await.unwrap();
        let output_ref = result.output_ref.unwrap();
        let shown = blobs.read_bytes(&output_ref).await.unwrap();
        assert_eq!(shown, br#"{"text":"A cat"}"#);
        let kept = harness::storage::BlobEdge::contains(output_ref, photo);
        assert!(blobs.edges().contains(&kept));
    }

    fn cut_off(text: &str, retryable: bool) -> ModelCallFailure {
        ModelCallFailure::from(ModelCallError {
            partial_text: Some(text.to_owned()),
            retryable,
            ..ModelCallError::new(ModelCallErrorKind::Truncated, "cut off")
        })
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_failure_is_final_once_no_attempt_is_left_and_keeps_the_text_that_arrived() {
        let blobs = harness::storage::InMemoryBlobStore::new();
        let call_id = harness::ToolCallId::new("call");
        let attempt = |failure, attempt| {
            let (blobs, call_id) = (&blobs, &call_id);
            async move { failed_attempt(blobs, call_id, &failure, attempt).await }
        };
        for number in 1..MAX_ATTEMPTS {
            let error = attempt(cut_off("", true), number).await.unwrap_err();
            assert!(matches!(error, CoreAgentIoError::Retryable { .. }));
            assert!(attempt(cut_off("", false), number).await.is_ok());
        }
        let result = attempt(cut_off("The first", true), MAX_ATTEMPTS)
            .await
            .unwrap();
        assert_eq!(result.status, ToolCallStatus::Failed);
        let whole = json!({ "kind": "truncated", "message": "cut off", "text": "The first" });
        let visible = result.model_visible_context_entries[0]
            .content
            .content_ref
            .clone();
        for reference in [result.output_ref.unwrap(), visible] {
            let bytes = blobs.read_bytes(&reference).await.unwrap();
            assert_eq!(serde_json::from_slice::<Value>(&bytes).unwrap(), whole);
        }
        let message = blobs.read_bytes(&result.error_ref.unwrap()).await.unwrap();
        assert_eq!(message, b"cut off");

        // A script can always read the kind.
        let long = "é".repeat(200 * 1024);
        let result = attempt(cut_off(&long, false), 1).await.unwrap();
        let output = blobs.read_bytes(&result.output_ref.unwrap()).await.unwrap();
        assert!(output.len() < MAX_PARTIAL_TEXT_BYTES + 100);
        let output: Value = serde_json::from_slice(&output).unwrap();
        assert!(long.starts_with(output["text"].as_str().unwrap()));
    }
}
