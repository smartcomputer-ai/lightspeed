//! `models/call`: the operations of `model_call` for a program, with files as blobs.

use api::{
    ModelAnswer, ModelCallInput as ApiInput, ModelCallParams, ModelCallResponse, ModelContent,
    ModelContentPart, ModelFile, ModelImage, ModelQuestion,
};
use llm_runtime::calls::ModelRoute;
use tools::{
    content::{ContentReference, DescribedReference},
    model_call::{
        Answer, Content, ContentPart, DecideInput, GenerateInput, ImageFile, ImageInput,
        ModelCallErrorKind, ModelCallInput, ModelCallOutput, Question, TranscribeInput,
    },
};

use super::*;
use crate::model_calls::ModelCallFailure;

impl GatewayAgentApi {
    pub(super) async fn call_model_impl(
        &self,
        params: ModelCallParams,
    ) -> Result<ModelCallResponse, AgentApiError> {
        let ModelCallParams {
            model,
            call,
            options,
        } = params;
        let route = ModelRoute {
            provider_id: model.provider_id,
            api_kind: model.api_kind,
            model: model.model,
        };
        let options = options.unwrap_or_default().into_iter().collect();
        let blobs: Arc<dyn BlobStore> = self.store.clone();
        self.model_calls
            .call_with_retries(&route, input_from_api(call)?, &options, &blobs)
            .await
            .map(output_to_api)
            .map_err(failure_to_api)
    }
}

fn input_from_api(input: ApiInput) -> Result<ModelCallInput, AgentApiError> {
    Ok(match input {
        ApiInput::Generate(input) => ModelCallInput::Generate(GenerateInput {
            instructions: input.instructions,
            content: content_from_api(input.content)?,
            schema: input
                .schema
                .map(|schema| serde_json::Value::Object(schema.into_iter().collect())),
        }),
        ApiInput::Decide(input) => ModelCallInput::Decide(DecideInput {
            content: content_from_api(input.content)?,
            questions: input
                .questions
                .into_iter()
                .map(|(name, question)| (name, question_from_api(question)))
                .collect(),
        }),
        ApiInput::Image(input) => ModelCallInput::Image(ImageInput {
            prompt: input.prompt,
            images: input
                .images
                .into_iter()
                .map(file_from_api)
                .collect::<Result<_, _>>()?,
            mask: input.mask.map(file_from_api).transpose()?,
        }),
        ApiInput::Transcribe(input) => ModelCallInput::Transcribe(TranscribeInput {
            audio: file_from_api(input.audio)?,
            language: input.language,
            prompt: input.prompt,
        }),
    })
}

fn content_from_api(content: ModelContent) -> Result<Content, AgentApiError> {
    Ok(match content {
        ModelContent::Text(text) => Content::text(text),
        ModelContent::Parts(parts) => Content(
            parts
                .into_iter()
                .map(|part| {
                    Ok(match part {
                        ModelContentPart::Text(part) => ContentPart::Text(part.text),
                        ModelContentPart::Json(part) => ContentPart::Json(part.json),
                        ModelContentPart::File(file) => ContentPart::File(file_from_api(file)?),
                    })
                })
                .collect::<Result<_, AgentApiError>>()?,
        ),
    })
}

/// Only full references: a request must not depend on whether a short one is still unique.
fn file_from_api(file: ModelFile) -> Result<ContentReference, AgentApiError> {
    let blob_ref = parse_blob_ref(&file.blob_ref)?;
    Ok(ContentReference::Described(DescribedReference {
        reference: blob_ref.to_string(),
        media_type: file.media_type,
        name: file.name,
    }))
}

fn question_from_api(question: ModelQuestion) -> Question {
    match question {
        ModelQuestion::YesNo { question } => Question::YesNo { question },
        ModelQuestion::Choice { question, choices } => Question::Choice { question, choices },
        ModelQuestion::Score { question, levels } => Question::Score { question, levels },
    }
}

fn output_to_api(output: ModelCallOutput) -> ModelCallResponse {
    let ModelCallOutput {
        text,
        json,
        answers,
        images,
        usage,
        // A program keeps its files itself.
        used: _,
    } = output;
    ModelCallResponse {
        text,
        json,
        answers: answers.map(|answers| {
            answers
                .into_iter()
                .map(|(name, answer)| (name, answer_to_api(answer)))
                .collect()
        }),
        images: images.map(|images| images.into_iter().map(image_to_api).collect()),
        usage,
    }
}

fn answer_to_api(answer: Answer) -> ModelAnswer {
    match answer {
        Answer::YesNo { probability } => ModelAnswer::YesNo(api::ModelYesNoAnswer { probability }),
        Answer::Choice {
            choice,
            probabilities,
        } => ModelAnswer::Choice(api::ModelChoiceAnswer {
            choice,
            probabilities,
        }),
        Answer::Score {
            score,
            probabilities,
        } => ModelAnswer::Score(api::ModelScoreAnswer {
            score,
            probabilities,
        }),
        Answer::Refused { refused } => ModelAnswer::Refused(api::ModelRefusedAnswer { refused }),
    }
}

fn image_to_api(image: ImageFile) -> ModelImage {
    ModelImage {
        blob_ref: image.stored.blob_ref.to_string(),
        media_type: image.file.media_type.unwrap_or_default(),
        name: image.stored.name.unwrap_or_default(),
        bytes: image.file.byte_len,
        width: image.width,
        height: image.height,
    }
}

fn failure_to_api(failure: ModelCallFailure) -> AgentApiError {
    let failed = match failure {
        ModelCallFailure::Refused(error) => return error,
        ModelCallFailure::Failed(failed) => failed,
    };
    let kind = match failed.kind {
        ModelCallErrorKind::InvalidRequest => AgentApiErrorKind::InvalidRequest,
        ModelCallErrorKind::Refused => AgentApiErrorKind::ModelAnswerRefused,
        ModelCallErrorKind::Truncated => AgentApiErrorKind::ModelAnswerTruncated,
        ModelCallErrorKind::InvalidOutput => AgentApiErrorKind::ModelAnswerInvalid,
        ModelCallErrorKind::Unavailable => AgentApiErrorKind::ModelUnavailable,
    };
    AgentApiError {
        partial_text: failed.partial_text.map(String::into_boxed_str),
        ..AgentApiError::new(kind, failed.message)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The API and the tool differ in their spelling and in nothing else.
    #[test]
    fn an_input_means_the_same_as_in_the_tool() {
        let blob = BlobRef::from_bytes(b"file").to_string();
        for (operation, api, tool) in [
            (
                "generate",
                json!({ "instructions": "Read", "content": [{ "text": "a" }, { "json": [1] }, { "blobRef": blob, "mediaType": "image/png", "name": "a.png" }], "schema": { "type": "object" } }),
                json!({ "instructions": "Read", "content": ["a", { "json": [1] }, { "ref": blob, "media_type": "image/png", "name": "a.png" }], "schema": { "type": "object" } }),
            ),
            (
                "decide",
                json!({ "content": "x", "questions": { "a": { "type": "yesNo", "question": "?" }, "b": { "type": "score", "question": "?", "levels": ["x", "y"] } } }),
                json!({ "content": "x", "questions": { "a": { "type": "yes_no", "question": "?" }, "b": { "type": "score", "question": "?", "levels": ["x", "y"] } } }),
            ),
            (
                "image",
                json!({ "prompt": "x", "images": [{ "blobRef": blob }], "mask": { "blobRef": blob } }),
                json!({ "prompt": "x", "images": [{ "ref": blob }], "mask": { "ref": blob } }),
            ),
            (
                "transcribe",
                json!({ "audio": { "blobRef": blob }, "language": "de" }),
                json!({ "audio": { "ref": blob }, "language": "de" }),
            ),
        ] {
            let params: ApiInput =
                serde_json::from_value(json!({ "operation": operation, "input": api })).unwrap();
            let operation = serde_json::from_value(json!(operation)).unwrap();
            assert_eq!(
                input_from_api(params).unwrap(),
                ModelCallInput::parse(operation, &tool).unwrap()
            );
        }
        let handle = ModelFile {
            blob_ref: "ref:0123456789abcdef".to_owned(),
            media_type: None,
            name: None,
        };
        let error = file_from_api(handle).unwrap_err();
        assert_eq!(error.kind, AgentApiErrorKind::InvalidRequest);
    }

    #[test]
    fn a_failure_can_be_told_apart_and_keeps_the_text_that_arrived() {
        let failed = llm_runtime::calls::ModelCallError {
            kind: ModelCallErrorKind::Truncated,
            message: "cut off".to_owned(),
            partial_text: Some("The".to_owned()),
            retryable: false,
            retry_after: None,
        };
        let error = failure_to_api(failed.into());
        assert_eq!(error.kind, AgentApiErrorKind::ModelAnswerTruncated);
        assert_eq!(error.partial_text.as_deref(), Some("The"));
        let missing = AgentApiError::not_found("no such provider");
        let error = failure_to_api(ModelCallFailure::Refused(missing.clone()));
        assert_eq!(error, missing);
    }
}
