use super::state::ActivityState;
use crate::audio::{Recording, SpeechToTextError};
use api::{TranscriptionFailure, TranscriptionFailureKind as Kind};
use harness::BlobRef;
use temporal_workflow::{TranscriptionActivityResult, TranscriptionWorkflowArgs};
use temporalio_sdk::activities::ActivityError;

fn activity_error(error: impl Into<anyhow::Error>) -> ActivityError {
    ActivityError::from(error.into())
}
fn failure(kind: Kind, message: impl Into<String>) -> TranscriptionFailure {
    TranscriptionFailure {
        kind,
        message: message.into(),
    }
}

pub(super) async fn execute(
    state: &ActivityState,
    args: TranscriptionWorkflowArgs,
) -> Result<TranscriptionActivityResult, ActivityError> {
    match transcribe(state, &args).await {
        Ok(transcript) => Ok(TranscriptionActivityResult::Succeeded {
            transcript_ref: transcript.to_string(),
        }),
        Err(ExecutionError::Terminal(failure)) => {
            Ok(TranscriptionActivityResult::Failed { failure })
        }
        Err(ExecutionError::Retry(error)) => Err(activity_error(anyhow::anyhow!(error))),
    }
}

enum ExecutionError {
    Terminal(TranscriptionFailure),
    Retry(String),
}
impl From<SpeechToTextError> for ExecutionError {
    fn from(error: SpeechToTextError) -> Self {
        match error {
            SpeechToTextError::InvalidAudio(message) => {
                Self::Terminal(failure(Kind::InvalidAudio, message))
            }
            SpeechToTextError::Storage => Self::Retry(error.to_string()),
            SpeechToTextError::Transcription(error) if error.failure.retryable => {
                Self::Retry(error.failure.message)
            }
            SpeechToTextError::Transcription(error) => {
                let kind = if error.configuration {
                    Kind::Configuration
                } else {
                    Kind::Provider
                };
                Self::Terminal(failure(kind, error.failure.message))
            }
        }
    }
}

async fn transcribe(
    state: &ActivityState,
    record: &TranscriptionWorkflowArgs,
) -> Result<BlobRef, ExecutionError> {
    let deps = state.audio();
    let request = &record.request;
    let source = BlobRef::parse(&request.audio.blob_ref).map_err(|_| {
        ExecutionError::Terminal(failure(Kind::InvalidAudio, "Invalid audio reference."))
    })?;
    let transcription = deps
        .speech
        .transcribe(
            deps.blobs.as_ref(),
            Recording {
                blob_ref: &source,
                mime: &request.audio.mime,
            },
            record.model.clone(),
            request.language.clone(),
            request.prompt.clone(),
        )
        .await?;
    let transcript = transcription.text.into_bytes();
    Ok(deps
        .blobs
        .put_bytes(transcript)
        .await
        .map_err(SpeechToTextError::from)?)
}
