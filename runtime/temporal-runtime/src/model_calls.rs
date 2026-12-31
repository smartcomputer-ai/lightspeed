//! One question to a model, without a session for it: what the tool `model_call` and the
//! API method `models/call` share. A call here is one attempt, and callers decide about
//! more of them.

use std::{sync::Arc, time::Duration};

use api::{AgentApiError, AgentApiErrorKind};
use harness::{
    ModelInputType,
    media::{MediaKind, media_kind, normalized_media_type, sniff_media_type},
    storage::{BlobStore, BlobStoreError},
};
use llm_runtime::calls::{
    InputFile, InputPart, MadeImage, ModelCallAnswer, ModelCallError, ModelCallFacts,
    ModelCallRequest, ModelCaller, ModelRoute, operation_for, options_schema,
};
use serde_json::{Map, Value};
use tools::{
    ToolError,
    content::{ContentReference, StoredContent, resolve_content},
    model_call::{
        Content, ContentPart, ImageFile, ModelCallErrorKind, ModelCallInput, ModelCallOutput,
        ModelOperation, TranscribeInput, check_against,
    },
};

use tokio::{
    sync::{Semaphore, SemaphorePermit},
    time::Instant,
};

use crate::{
    audio::{MAX_AUDIO_BYTES, Recording, SpeechToText, SpeechToTextError, sniff_audio_mime},
    gateway::service::ModelDiscoveryService,
};

/// Images are scaled down before they are sent, so this mostly bounds memory.
const MAX_FILE_BYTES: u64 = 25 * 1024 * 1024;
const MAX_TOTAL_FILE_BYTES: u64 = 50 * 1024 * 1024;
const MAX_TEXT_FILE_BYTES: u64 = 1024 * 1024;
const SNIFFED_BYTES: usize = 64;

/// Room for the files of all calls that a process makes at the same time. A call keeps its
/// part until it ends, because it sends the files in more than one form.
const MAX_FILE_BYTES_IN_MEMORY: usize = 256 * 1024 * 1024;
static FILE_ROOM: Semaphore = Semaphore::const_new(MAX_FILE_BYTES_IN_MEMORY);

/// Attempts at one call, for the tool and the API alike.
pub(crate) const MAX_ATTEMPTS: u32 = temporal_workflow::TOOL_RETRY_SAFE_MAX_ATTEMPTS as u32;
/// Whoever is told to come back later than this gets the failure instead of the wait.
pub(crate) const MAX_RETRY_WAIT: Duration = temporal_workflow::TOOL_MODEL_CALL_RETRY_MAX_INTERVAL;

/// The most that one attempt may take. A provider client gives up a little earlier, and the
/// activity of a tool call a little later.
const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(295);
/// The most that the API works on one call, waits between attempts included. Many HTTP
/// clients give up after five minutes, and the answer would be lost.
const API_CALL_TIMEOUT: Duration = Duration::from_secs(288);
/// An attempt with less time than this isn't started. The slowest answers take about 100
/// seconds.
const MIN_API_ATTEMPT: Duration = Duration::from_secs(120);

/// Asks the models of one universe.
pub struct ModelCalls {
    discovery: Arc<ModelDiscoveryService>,
    caller: ModelCaller,
    speech: SpeechToText,
}

/// Why an attempt gave no complete answer.
#[derive(Clone, Debug, thiserror::Error)]
pub(crate) enum ModelCallFailure {
    /// The catalog doesn't let this model be called, or doesn't know the provider.
    #[error("{}", .0.message)]
    Refused(AgentApiError),
    #[error(transparent)]
    Failed(#[from] ModelCallError),
}

impl ModelCallFailure {
    pub(crate) fn kind(&self) -> ModelCallErrorKind {
        match self {
            Self::Refused(error) if error.kind == AgentApiErrorKind::Internal => {
                ModelCallErrorKind::Unavailable
            }
            Self::Refused(_) => ModelCallErrorKind::InvalidRequest,
            Self::Failed(error) => error.kind,
        }
    }

    pub(crate) fn partial_text(&self) -> Option<&str> {
        match self {
            Self::Refused(_) => None,
            Self::Failed(error) => error.partial_text.as_deref(),
        }
    }

    /// Whether the same request may work after a wait that is worth it, and what the
    /// provider said about its length.
    pub(crate) fn retry(&self) -> Option<Option<Duration>> {
        match self {
            Self::Refused(error) => (error.kind == AgentApiErrorKind::Internal).then_some(None),
            Self::Failed(error) => (error.retryable
                && error.retry_after.is_none_or(|wait| wait <= MAX_RETRY_WAIT))
            .then_some(error.retry_after),
        }
    }
}

impl ModelCalls {
    pub(crate) fn new(
        discovery: Arc<ModelDiscoveryService>,
        caller: ModelCaller,
        speech: SpeechToText,
    ) -> Self {
        Self {
            discovery,
            caller,
            speech,
        }
    }

    /// One attempt for a tool call, whose activity decides about more.
    pub(crate) async fn call_once(
        &self,
        route: &ModelRoute,
        input: ModelCallInput,
        options: &Map<String, Value>,
        blobs: &Arc<dyn BlobStore>,
    ) -> Result<ModelCallOutput, ModelCallFailure> {
        self.call(route, input, options, blobs, ATTEMPT_TIMEOUT)
            .await
    }

    async fn call(
        &self,
        route: &ModelRoute,
        input: ModelCallInput,
        options: &Map<String, Value>,
        blobs: &Arc<dyn BlobStore>,
        limit: Duration,
    ) -> Result<ModelCallOutput, ModelCallFailure> {
        tokio::time::timeout(limit, self.attempt(route, input, options, blobs))
            .await
            .unwrap_or_else(|_| {
                let message = format!("no answer within {} seconds", limit.as_secs());
                Err(ModelCallError::new(ModelCallErrorKind::Unavailable, message).into())
            })
    }

    /// Everything that can be refused is refused before a provider hears of it, and before a
    /// file is read as far as possible.
    async fn attempt(
        &self,
        route: &ModelRoute,
        input: ModelCallInput,
        options: &Map<String, Value>,
        blobs: &Arc<dyn BlobStore>,
    ) -> Result<ModelCallOutput, ModelCallFailure> {
        check_operation(route, input.operation())?;
        input.validate().map_err(tool_failure)?;
        let facts = self
            .discovery
            .call_facts(route)
            .await
            .map_err(ModelCallFailure::Refused)?;
        check_against(
            "options",
            &options_schema(route, &facts),
            &Value::Object(options.clone()),
        )
        .map_err(tool_failure)?;
        let mut files = Files {
            model: &route.model,
            facts: &facts,
            blobs,
            used: Vec::new(),
            total_bytes: 0,
            room: None,
        };
        let request = match input {
            ModelCallInput::Generate(input) => ModelCallRequest::Generate {
                instructions: input.instructions,
                content: files.content(input.content).await?,
                schema: input.schema,
            },
            ModelCallInput::Decide(input) => ModelCallRequest::Decide {
                content: files.content(input.content).await?,
                questions: input.questions,
            },
            ModelCallInput::Image(input) => {
                let has_mask = input.mask.is_some();
                let references: Vec<_> = input.images.into_iter().chain(input.mask).collect();
                let mut images = files.images(&references).await?;
                ModelCallRequest::Image {
                    prompt: input.prompt,
                    mask: if has_mask { images.pop() } else { None },
                    images,
                }
            }
            ModelCallInput::Transcribe(input) => {
                return self.transcribe(route, input, files).await;
            }
        };
        let reply = self.caller.call(route, &facts, request, options).await?;
        let mut output = ModelCallOutput {
            usage: reply.usage,
            used: files.used,
            ..Default::default()
        };
        match reply.answer {
            ModelCallAnswer::Text(text) => output.text = Some(text),
            ModelCallAnswer::Json(json) => output.json = Some(json),
            ModelCallAnswer::Answers(answers) => output.answers = Some(answers),
            ModelCallAnswer::Images(images) => {
                output.images = Some(store_images(blobs, images).await?);
            }
        }
        Ok(output)
    }

    /// Up to three attempts, for a caller without a workflow behind it. Dropping the
    /// future ends the request to the provider.
    pub(crate) async fn call_with_retries(
        &self,
        route: &ModelRoute,
        input: ModelCallInput,
        options: &Map<String, Value>,
        blobs: &Arc<dyn BlobStore>,
    ) -> Result<ModelCallOutput, ModelCallFailure> {
        let until = Instant::now() + API_CALL_TIMEOUT;
        let mut attempt = 1;
        loop {
            let left = until.saturating_duration_since(Instant::now());
            let result = self.call(route, input.clone(), options, blobs, left).await;
            let Err(failed) = result else {
                return result;
            };
            let Some(wait) = next_wait(&failed, attempt, until - Instant::now()) else {
                return Err(failed);
            };
            tracing::debug!(attempt, ?wait, error = %failed, "asking the model again");
            tokio::time::sleep(wait).await;
            attempt += 1;
        }
    }

    async fn transcribe(
        &self,
        route: &ModelRoute,
        input: TranscribeInput,
        mut files: Files<'_>,
    ) -> Result<ModelCallOutput, ModelCallFailure> {
        let blobs = files.blobs;
        let file = resolve_content(blobs.as_ref(), &input.audio)
            .await
            .map_err(tool_failure)?;
        let header = header(blobs, &file).await?;
        let Some(mime) = sniff_audio_mime(&header).or(file.media_type.as_deref()) else {
            return Err(invalid(format!("{} is no audio file", label(&file))).into());
        };
        if file.byte_len > MAX_AUDIO_BYTES {
            return Err(too_large(&file, MAX_AUDIO_BYTES).into());
        }
        files.total_bytes = file.byte_len;
        files.reserve().await;
        let transcription = self
            .speech
            .transcribe(
                blobs.as_ref(),
                Recording {
                    blob_ref: &file.blob_ref,
                    mime,
                },
                api::ModelConfig {
                    provider_id: route.provider_id.clone(),
                    api_kind: route.api_kind.clone(),
                    model: route.model.clone(),
                },
                input.language,
                input.prompt,
            )
            .await
            .map_err(|error| match error {
                SpeechToTextError::InvalidAudio(message) => invalid(message),
                SpeechToTextError::Transcription(error) => error.failure,
                SpeechToTextError::Storage => ModelCallError {
                    retryable: true,
                    ..ModelCallError::new(ModelCallErrorKind::Unavailable, error.to_string())
                },
            })?;
        Ok(ModelCallOutput {
            text: Some(transcription.text),
            usage: transcription.usage,
            used: vec![file.blob_ref],
            ..Default::default()
        })
    }
}

fn check_operation(route: &ModelRoute, wanted: ModelOperation) -> Result<(), ModelCallError> {
    let ModelRoute {
        api_kind, model, ..
    } = route;
    match operation_for(api_kind) {
        Some(operation) if operation == wanted => Ok(()),
        Some(operation) => Err(invalid(format!(
            "{model} has the operation {operation}, not {wanted}"
        ))),
        None => Err(invalid(format!("models of {api_kind} can't be called"))),
    }
}

/// How long to wait before another attempt that still has time for an answer.
fn next_wait(failed: &ModelCallFailure, attempt: u32, left: Duration) -> Option<Duration> {
    let asked = failed.retry().filter(|_| attempt < MAX_ATTEMPTS)?;
    let wait = asked.unwrap_or(Duration::from_secs(1 << (attempt - 1)));
    (wait + MIN_API_ATTEMPT <= left).then_some(wait)
}

/// Reads the files of one call, after its model is known.
struct Files<'a> {
    model: &'a str,
    facts: &'a ModelCallFacts,
    blobs: &'a Arc<dyn BlobStore>,
    used: Vec<harness::BlobRef>,
    total_bytes: u64,
    room: Option<SemaphorePermit<'static>>,
}

impl Files<'_> {
    /// Waits until the checked files have room. Once for all of them: a call that waits while
    /// it has room already could wait for others that do the same.
    async fn reserve(&mut self) {
        let bytes = u32::try_from(self.total_bytes).expect("the files of a call are bounded");
        let room = FILE_ROOM.acquire_many(bytes).await;
        self.room = Some(room.expect("the room for files is never closed"));
    }

    async fn content(&mut self, content: Content) -> Result<Vec<InputPart>, ModelCallError> {
        let mut checked = Vec::with_capacity(content.0.len());
        // All of them are checked before the first is read.
        for part in &content.0 {
            checked.push(match part {
                ContentPart::File(reference) => Some(self.check(reference).await?),
                _ => None,
            });
        }
        self.reserve().await;
        let mut parts = Vec::with_capacity(checked.len());
        for (part, file) in content.0.into_iter().zip(checked) {
            parts.push(match (part, file) {
                (ContentPart::Text(text), _) => InputPart::Text(text),
                (ContentPart::Json(json), _) => InputPart::Json(json),
                (ContentPart::File(_), Some((file, media_type))) => {
                    InputPart::File(self.read(&file, media_type).await?)
                }
                (ContentPart::File(_), None) => unreachable!("every file was checked"),
            });
        }
        Ok(parts)
    }

    async fn images(
        &mut self,
        references: &[ContentReference],
    ) -> Result<Vec<InputFile>, ModelCallError> {
        let mut checked = Vec::with_capacity(references.len());
        for reference in references {
            let (file, media_type) = self.check(reference).await?;
            if media_kind(&media_type) != Some(MediaKind::Image) {
                return Err(invalid(format!("{} is no image", label(&file))));
            }
            checked.push((file, media_type));
        }
        self.reserve().await;
        let mut images = Vec::with_capacity(checked.len());
        for (file, media_type) in checked {
            images.push(self.read(&file, media_type).await?);
        }
        Ok(images)
    }

    /// The type and the size, both checked. A file of unknown type has to be text.
    async fn check(
        &mut self,
        reference: &ContentReference,
    ) -> Result<(StoredContent, String), ModelCallError> {
        let file = resolve_content(self.blobs.as_ref(), reference)
            .await
            .map_err(tool_failure)?;
        // What the bytes show counts more than what somebody called them.
        let header = header(self.blobs, &file).await?;
        let media_type = sniff_media_type(&header)
            .map(str::to_owned)
            .or_else(|| {
                let named = file.media_type.as_deref().map(normalized_media_type);
                named.filter(|media_type| media_type != "application/octet-stream")
            })
            .or_else(|| sniff_audio_mime(&header).map(str::to_owned))
            .unwrap_or_else(|| "text/plain".to_owned());
        let kind = media_kind(&media_type);
        let wanted = match kind {
            Some(MediaKind::Image) => ModelInputType::Image,
            Some(MediaKind::Document) => ModelInputType::Pdf,
            None => ModelInputType::Text,
        };
        if media_type.starts_with("audio/") || media_type.starts_with("video/") {
            return Err(invalid(format!(
                "{} is {media_type}, which this operation doesn't take",
                label(&file)
            )));
        }
        if let Some(types) = &self.facts.input_types
            && !types.contains(&wanted)
        {
            let types = types.iter().copied().map(plural).collect::<Vec<_>>();
            return Err(invalid(format!(
                "{} takes no {}, only {}: {}",
                self.model,
                plural(wanted),
                types.join(", "),
                label(&file)
            )));
        }
        let limit = if kind.is_some() {
            MAX_FILE_BYTES
        } else {
            MAX_TEXT_FILE_BYTES
        };
        if file.byte_len > limit {
            return Err(too_large(&file, limit));
        }
        self.used.push(file.blob_ref.clone());
        self.total_bytes += file.byte_len;
        if self.total_bytes > MAX_TOTAL_FILE_BYTES {
            return Err(invalid(format!(
                "the files of one call have at most {} MiB together",
                MAX_TOTAL_FILE_BYTES / 1024 / 1024
            )));
        }
        Ok((file, media_type))
    }

    async fn read(
        &self,
        file: &StoredContent,
        media_type: String,
    ) -> Result<InputFile, ModelCallError> {
        Ok(InputFile {
            bytes: self
                .blobs
                .read_bytes(&file.blob_ref)
                .await
                .map_err(storage_failure)?,
            media_type,
            name: file.name.clone(),
        })
    }
}

async fn header(
    blobs: &Arc<dyn BlobStore>,
    file: &StoredContent,
) -> Result<Vec<u8>, ModelCallError> {
    blobs
        .read_blob_range(&file.blob_ref, 0, SNIFFED_BYTES)
        .await
        .map_err(storage_failure)
}

/// Keeps what the model made. Descriptors are complete, so that a program can pass one on.
async fn store_images(
    blobs: &Arc<dyn BlobStore>,
    images: Vec<MadeImage>,
) -> Result<Vec<ImageFile>, ModelCallError> {
    let mut files = Vec::with_capacity(images.len());
    for (index, image) in images.into_iter().enumerate() {
        let extension = match image.media_type.as_str() {
            "image/jpeg" => "jpg",
            "image/webp" => "webp",
            "image/svg+xml" => "svg",
            _ => "png",
        };
        let content = StoredContent {
            byte_len: image.bytes.len() as u64,
            blob_ref: store_image(blobs, image.bytes).await?,
            name: Some(format!("image-{}.{extension}", index + 1)),
            media_type: Some(image.media_type),
        };
        files.push(ImageFile {
            file: content.descriptor(),
            stored: content,
            width: image.width,
            height: image.height,
        });
    }
    Ok(files)
}

/// Tries again by itself: another attempt at the call would order and pay for new images.
async fn store_image(
    blobs: &Arc<dyn BlobStore>,
    bytes: Vec<u8>,
) -> Result<harness::BlobRef, ModelCallError> {
    let mut wait = Duration::from_millis(250);
    loop {
        match blobs.put_bytes(bytes.clone()).await {
            Ok(content_ref) => return Ok(content_ref),
            Err(error) if wait > Duration::from_secs(8) => {
                return Err(ModelCallError::new(
                    ModelCallErrorKind::Unavailable,
                    format!("the image was made, but can't be stored: {error}"),
                ));
            }
            Err(error) => tracing::warn!(%error, "storing an image of a model again"),
        }
        tokio::time::sleep(wait).await;
        wait *= 2;
    }
}

fn plural(input_type: ModelInputType) -> &'static str {
    match input_type {
        ModelInputType::Text => "text",
        ModelInputType::Image => "images",
        ModelInputType::Pdf => "PDFs",
        ModelInputType::Audio => "audio",
    }
}

fn label(file: &StoredContent) -> String {
    match &file.name {
        Some(name) => name.clone(),
        None => file.reference(),
    }
}

fn too_large(file: &StoredContent, limit: u64) -> ModelCallError {
    invalid(format!(
        "{} has {} bytes, more than the {limit} that a call takes",
        label(file),
        file.byte_len
    ))
}

pub(crate) fn invalid(message: impl Into<String>) -> ModelCallError {
    ModelCallError::new(ModelCallErrorKind::InvalidRequest, message)
}

fn storage_failure(error: BlobStoreError) -> ModelCallError {
    match error {
        BlobStoreError::Store { .. } => ModelCallError {
            retryable: true,
            ..ModelCallError::new(
                ModelCallErrorKind::Unavailable,
                format!("files can't be read or stored: {error}"),
            )
        },
        error => invalid(error.to_string()),
    }
}

pub(crate) fn tool_failure(error: ToolError) -> ModelCallError {
    match error {
        ToolError::InvalidRequest { message } => invalid(message),
        ToolError::BlobStore(error) => storage_failure(error),
        error => invalid(error.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use harness::storage::InMemoryBlobStore;
    use serde_json::json;

    use super::*;

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\nrest";

    struct Fixture {
        facts: ModelCallFacts,
        blobs: Arc<dyn BlobStore>,
    }

    impl Fixture {
        fn new(input_types: Option<Vec<ModelInputType>>) -> Self {
            Self {
                facts: ModelCallFacts {
                    input_types,
                    ..Default::default()
                },
                blobs: Arc::new(InMemoryBlobStore::new()),
            }
        }

        fn files(&self) -> Files<'_> {
            Files {
                model: "reader",
                facts: &self.facts,
                blobs: &self.blobs,
                used: Vec::new(),
                total_bytes: 0,
                room: None,
            }
        }

        async fn stored(&self, bytes: &[u8], media_type: Option<&str>) -> ContentReference {
            let content_ref = self.blobs.put_bytes(bytes.to_vec()).await;
            let mut file = json!({ "ref": content_ref.unwrap(), "name": "file" });
            if let Some(media_type) = media_type {
                file["media_type"] = json!(media_type);
            }
            serde_json::from_value(file).unwrap()
        }

        async fn read(&self, file: ContentReference) -> Result<Vec<InputPart>, ModelCallError> {
            self.files()
                .content(Content(vec![ContentPart::File(file)]))
                .await
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn the_type_of_a_file_comes_from_its_bytes_first() {
        let fixture = Fixture::new(None);
        for (bytes, named, read) in [
            (PNG, None, "image/png"),
            (PNG, Some("image/jpeg"), "image/png"),
            (&b"%PDF-1.7"[..], None, "application/pdf"),
            (b"a,b", Some("text/csv; charset=utf-8"), "text/csv"),
            (b"plain", Some("application/octet-stream"), "text/plain"),
            (b"plain", None, "text/plain"),
        ] {
            let file = fixture.stored(bytes, named).await;
            let parts = fixture.read(file).await.unwrap();
            let expected = InputFile {
                bytes: bytes.to_vec(),
                media_type: read.to_owned(),
                name: Some("file".to_owned()),
            };
            assert_eq!(parts, [InputPart::File(expected)]);
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn files_that_a_model_does_not_take_are_refused() {
        let fixture = Fixture::new(Some(vec![ModelInputType::Text]));
        let large = vec![b'a'; MAX_TEXT_FILE_BYTES as usize + 1];
        for (bytes, named, message) in [
            (PNG, None, "reader takes no images, only text"),
            (&b"OggS\0"[..], None, "audio/ogg"),
            (b"moving", Some("video/mp4"), "video/mp4"),
            (&large[..], None, "bytes, more than"),
        ] {
            let file = fixture.stored(bytes, named).await;
            let error = fixture.read(file).await.unwrap_err();
            assert_eq!(error.kind, ModelCallErrorKind::InvalidRequest);
            assert!(error.message.contains(message), "{error}");
        }
        let missing = harness::BlobRef::from_bytes(b"absent").into();
        assert!(!fixture.read(missing).await.unwrap_err().retryable);

        let anything = Fixture::new(None);
        let text = anything.stored(b"text", None).await;
        let error = anything.files().images(&[text]).await.unwrap_err();
        assert!(error.message.contains("no image"), "{error}");
    }

    #[test]
    fn a_long_wait_is_a_failure_rather_than_a_pause() {
        let failed = |retryable, retry_after| {
            ModelCallFailure::from(ModelCallError {
                retryable,
                retry_after,
                ..ModelCallError::new(ModelCallErrorKind::Unavailable, "busy")
            })
        };
        assert_eq!(failed(true, None).retry(), Some(None));
        let longest = Some(MAX_RETRY_WAIT);
        assert_eq!(failed(true, longest).retry(), Some(longest));
        let hour = Some(Duration::from_secs(3600));
        assert_eq!(failed(true, hour).retry(), None);
        assert_eq!(failed(false, None).retry(), None);
        let internal = ModelCallFailure::Refused(AgentApiError::internal("down"));
        assert_eq!(internal.retry(), Some(None));
        assert_eq!(internal.kind(), ModelCallErrorKind::Unavailable);
        let refused = ModelCallFailure::Refused(AgentApiError::not_found("no provider"));
        assert_eq!(refused.retry(), None);
        assert_eq!(refused.kind(), ModelCallErrorKind::InvalidRequest);
    }

    #[test]
    fn no_attempt_starts_that_has_no_time_for_an_answer() {
        let busy = |retry_after| {
            ModelCallFailure::from(ModelCallError {
                retryable: true,
                retry_after,
                ..ModelCallError::new(ModelCallErrorKind::Unavailable, "busy")
            })
        };
        let seconds = Duration::from_secs;
        assert_eq!(next_wait(&busy(None), 1, seconds(280)), Some(seconds(1)));
        assert_eq!(next_wait(&busy(None), 2, seconds(280)), Some(seconds(2)));
        assert_eq!(next_wait(&busy(None), MAX_ATTEMPTS, seconds(280)), None);
        assert_eq!(next_wait(&busy(None), 1, seconds(120)), None);
        let asked = busy(Some(seconds(50)));
        assert_eq!(next_wait(&asked, 1, seconds(170)), Some(seconds(50)));
        assert_eq!(next_wait(&asked, 1, seconds(169)), None);
        // Whoever waits for the API and whoever runs a tool call hear of a failure in time.
        assert!(API_CALL_TIMEOUT < seconds(290));
        assert!(ATTEMPT_TIMEOUT < temporal_workflow::TOOL_MODEL_CALL_OPERATION_TIMEOUT);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn files_wait_for_room_that_other_calls_have() {
        let fixture = Fixture::new(None);
        let part = ContentPart::File(fixture.stored(b"text", None).await);
        let others = FILE_ROOM
            .acquire_many(MAX_FILE_BYTES_IN_MEMORY as u32)
            .await
            .unwrap();
        let mut files = fixture.files();
        let mut reading = Box::pin(files.content(Content(vec![part])));
        assert!(futures_util::poll!(reading.as_mut()).is_pending());
        drop(others);
        reading.await.unwrap();
        assert_eq!(
            files.room.as_ref().map(SemaphorePermit::num_permits),
            Some(4)
        );
    }

    #[test]
    fn a_model_only_does_what_its_api_is_for() {
        let route = |api_kind: &str| ModelRoute {
            provider_id: "lab".to_owned(),
            api_kind: api_kind.to_owned(),
            model: "m".to_owned(),
        };
        assert!(check_operation(&route("openai:images"), ModelOperation::Image).is_ok());
        let error = check_operation(&route("openai:images"), ModelOperation::Decide).unwrap_err();
        assert!(error.message.contains("has the operation image"));
        assert!(check_operation(&route("lab:magic"), ModelOperation::Decide).is_err());
    }
}
