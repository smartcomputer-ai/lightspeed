//! Model-facing image normalization.
//!
//! Adapters send every image as a bounded copy rather than the stored bytes:
//! no side above [`MAX_IMAGE_SIDE`] pixels and no more than
//! [`MAX_IMAGE_BYTES`]. The cap is fixed and independent of the request, so
//! an image lowers to the same bytes on its first request and its last;
//! a cap that tightened as a session accumulated images would rewrite history
//! the provider has already seen, invalidating its prompt cache and preserved
//! reasoning. Compliant images pass through byte-identical.
//!
//! The copy exists only in the provider request. Stored blobs, context
//! entries, and references keep referring to the original, because a
//! session may change models and a copy computed for one request shape must
//! not become durable state.
//!
//! A whole request is also held to one media budget, the same for every
//! provider and model: [`RequestMedia`] omits the oldest media when the
//! request would carry too many items or too many bytes.
//!
//! A route known to accept only some media, or text only, carries no media
//! it does not take: [`MediaRoute`] decides, entry by entry, whether media
//! lowers as usual, is replaced by a note, or fails the request. When nothing
//! describes the model, the provider judges; a request it rejects while
//! carrying media the run did not bring is sent once more without that media,
//! see [`HistoryMedia`].

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::io::Cursor;
use std::sync::{Mutex, OnceLock};

use base64::Engine as _;
use harness::{
    BlobRef, ContextEntry, ContextEntryId, ContextEntryKind, ContextEntrySource, ModelInputType,
    RunId, storage::BlobStore,
};
use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::{CompressionType, FilterType as PngFilter, PngEncoder};
use image::imageops::FilterType;
use image::{DynamicImage, GenericImageView, ImageDecoder, ImageFormat, ImageReader, RgbImage};

use crate::error::{LlmAdapterError, LlmAdapterResult};

/// Longest side, in pixels, of any image sent to a model. Anthropic rejects
/// requests with more than 20 images when any side exceeds 2000 px, and
/// counts images from earlier turns; every provider downscales larger images
/// itself, so the cap gives up little.
pub const MAX_IMAGE_SIDE: u32 = 2000;
/// Largest image payload sent to a model, before base64 encoding: 5 MiB once
/// encoded, half of Anthropic's 10 MB per-image limit.
pub const MAX_IMAGE_BYTES: usize = 5 * 1024 * 1024 / 4 * 3;
/// Fixed JPEG quality for re-encoded images. Changing it, the resampling
/// filter, or the codec crate version changes the bytes of every normalized
/// image once, like any other history edit.
const JPEG_QUALITY: u8 = 85;
/// Upper bound on normalized copies held in memory per worker. Normalization
/// is deterministic, so a miss only costs a decode.
const CACHE_CAPACITY_BYTES: usize = 64 * 1024 * 1024;

/// Most media items one request carries. Anthropic accepts 100 images per
/// request on 200k-context models and more elsewhere; OpenAI accepts more.
pub const MAX_REQUEST_MEDIA_ITEMS: usize = 100;
/// Most encoded media bytes one request carries, leaving room for text below
/// Anthropic's 32 MB request body limit; OpenAI's limits are higher.
pub const MAX_REQUEST_MEDIA_BYTES: usize = 24 * 1024 * 1024;
/// Omitted media is counted in whole chunks, so the cut point moves once per
/// chunk of new media rather than every turn: each move rewrites history the
/// provider has seen, invalidating its prompt cache and preserved reasoning.
const OMISSION_CHUNK: usize = 10;
/// Rounding to a chunk never omits media below this many of the newest items
/// that fit, so a single large tool batch keeps its newest images.
const MIN_KEPT_MEDIA: usize = 4;

/// The media type of an entry that lowers as a provider-native image or PDF
/// block. These are the only binary media a context holds: admission and
/// tools accept nothing else, audio is transcribed before it is admitted, and
/// text documents lower as text.
pub fn binary_media_type(entry: &ContextEntry) -> Option<&str> {
    if !matches!(entry.kind, ContextEntryKind::Message { .. }) {
        return None;
    }
    let media_type = entry.content.media_type.as_deref();
    crate::blob_io::image_media_type(media_type).or_else(|| {
        media_type.filter(|_| {
            crate::blob_io::document_entry(entry).is_some_and(|document| document.is_pdf)
        })
    })
}

/// Whether `entry` is input that `current_run` started with. A request that
/// belongs to no run brought nothing. Steering does not count: the run has
/// something else to do, so an attachment that cannot be read is left out and
/// never fails it.
fn brought_by_run(entry: &ContextEntry, current_run: Option<RunId>) -> bool {
    matches!(&entry.source, ContextEntrySource::RunInput { run_id, .. }
        if current_run == Some(*run_id))
}

/// The binary media a route takes besides text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MediaInputs {
    pub images: bool,
    pub pdfs: bool,
}

impl MediaInputs {
    /// Images and PDFs.
    pub const ALL: Self = Self {
        images: true,
        pdfs: true,
    };
    /// Images, but no PDFs.
    pub const IMAGES: Self = Self {
        images: true,
        pdfs: false,
    };
    /// Text only.
    pub const TEXT_ONLY: Self = Self {
        images: false,
        pdfs: false,
    };

    /// The media a model reads, from the input types recorded for its run.
    pub fn from_input_types(types: &BTreeSet<ModelInputType>) -> Self {
        Self {
            images: types.contains(&ModelInputType::Image),
            pdfs: types.contains(&ModelInputType::Pdf),
        }
    }

    /// Whether binary media of `media_type` is taken: an image type, or
    /// otherwise a PDF, see [`binary_media_type`].
    pub(crate) fn takes(self, media_type: &str) -> bool {
        if crate::blob_io::image_media_type(Some(media_type)).is_some() {
            self.images
        } else {
            self.pdfs
        }
    }

    /// What the model does not take, completing "this model ..." or
    /// "<model> ...".
    fn limitation(self) -> &'static str {
        match (self.images, self.pdfs) {
            (false, false) => "accepts text only",
            (true, false) => "does not accept PDFs",
            (false, true) => "does not accept images",
            (true, true) => "accepts images and PDFs",
        }
    }
}

/// How the route of one request takes images and PDFs. An adapter limits a
/// route only when it knows the limit for certain; any other route is
/// `Native`, and the provider stays the judge of what its model reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaRoute<'a> {
    /// Media lowers as provider-native blocks.
    Native,
    /// The route takes only the media `accepts` names; all other media is
    /// omitted or refused, see [`MediaRoute::treatment`]. `model` names it in
    /// the failure a user reads. `current_run` is the run the request
    /// generates for; a compaction request has none.
    Limited {
        model: &'a str,
        accepts: MediaInputs,
        current_run: Option<RunId>,
    },
    /// Media the current run did not bring is omitted, whatever its type;
    /// media the current run brought is treated as on a `Limited` route that
    /// takes `accepts`. Used to send a request again after the provider
    /// rejected it while it carried such media, see
    /// [`HistoryMedia::Withheld`].
    Withholding {
        model: &'a str,
        accepts: MediaInputs,
        current_run: Option<RunId>,
    },
}

/// What a request does with media its current run did not bring as input:
/// anything a tool produced (a child agent's attachments included), steering,
/// earlier runs' input, and edits.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HistoryMedia {
    /// Sent as the request's route decides.
    #[default]
    Sent,
    /// Replaced by a note. The runtime sends a request this way once, after
    /// the provider rejected it carrying such media: a model that reads no
    /// images or PDFs, and that nothing describes, otherwise fails every
    /// request of its session for as long as the media is in its context.
    Withheld,
}

/// What a route does with one context entry's media.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaTreatment {
    /// Lowered as usual: the route takes it, or the entry is not media.
    Lower,
    /// Replaced by a text note, see [`MediaRoute::omission_note`]. The
    /// context keeps the media, so a session that moves to a model that reads
    /// it shows it again.
    Omit,
    /// The request is refused before it is lowered, see
    /// [`MediaRoute::reject_current_run_media`].
    Reject,
}

impl<'a> MediaRoute<'a> {
    /// A route that accepts text only.
    pub fn text_only(model: &'a str, current_run: Option<RunId>) -> Self {
        MediaRoute::Limited {
            model,
            accepts: MediaInputs::TEXT_ONLY,
            current_run,
        }
    }

    /// This route as a request on `model` for `current_run` sends it with
    /// `history`. Withheld media leaves the current run's own media as this
    /// route treats it.
    pub fn with_history_media(
        self,
        history: HistoryMedia,
        model: &'a str,
        current_run: Option<RunId>,
    ) -> Self {
        match history {
            HistoryMedia::Sent => self,
            HistoryMedia::Withheld => MediaRoute::Withholding {
                model,
                accepts: self.accepts(),
                current_run,
            },
        }
    }

    /// The media this route takes.
    pub fn accepts(self) -> MediaInputs {
        match self {
            Self::Native => MediaInputs::ALL,
            Self::Limited { accepts, .. } | Self::Withholding { accepts, .. } => accepts,
        }
    }

    /// A limited route refuses media it does not take when the current run
    /// brought it as input, so whoever sent it learns it was not read. All
    /// other media it does not take (steering, earlier runs' input, anything a
    /// tool produced, edits) is omitted: refusing it would fail a run that was
    /// asked something else, or every later request of the session. A withholding
    /// route also omits that other media when it would take it.
    pub fn treatment(self, entry: &ContextEntry) -> MediaTreatment {
        let (accepts, current_run, withholding) = match self {
            Self::Native => return MediaTreatment::Lower,
            Self::Limited {
                accepts,
                current_run,
                ..
            } => (accepts, current_run, false),
            Self::Withholding {
                accepts,
                current_run,
                ..
            } => (accepts, current_run, true),
        };
        let Some(media_type) = binary_media_type(entry) else {
            return MediaTreatment::Lower;
        };
        let brought_now = brought_by_run(entry, current_run);
        if withholding && !brought_now {
            MediaTreatment::Omit
        } else if accepts.takes(media_type) {
            MediaTreatment::Lower
        } else if brought_now {
            MediaTreatment::Reject
        } else {
            MediaTreatment::Omit
        }
    }

    /// Whether this route, on a request for `current_run`, sends media of
    /// `entries` that run did not bring, which [`HistoryMedia::Withheld`]
    /// would leave out. A native route records no run, so it is named here.
    pub fn sends_history_media(self, entries: &[ContextEntry], current_run: Option<RunId>) -> bool {
        if matches!(self, Self::Withholding { .. }) {
            return false;
        }
        entries.iter().any(|entry| {
            binary_media_type(entry).is_some()
                && !brought_by_run(entry, current_run)
                && self.treatment(entry) == MediaTreatment::Lower
        })
    }

    /// The text sent in place of media this route omits, saying why and that
    /// loading it again would not help: `[document: a.pdf · ref:3f9a2c1d4e7b5a60
    /// · application/pdf not shown: this model does not accept PDFs. Do not
    /// load it again.]`. Media a withholding route omits although the model
    /// may read it is `not shown: the provider rejected a request that
    /// carried it`. The reference stays, so the model can still name the media,
    /// and the text is a pure function of the entry and the route, so it
    /// never changes between requests on one route.
    pub fn omission_note(self, entry: &ContextEntry) -> String {
        let announcement = crate::blob_io::media_announcement(entry);
        let inner = announcement
            .strip_prefix('[')
            .and_then(|rest| rest.strip_suffix(']'))
            .unwrap_or(&announcement);
        let accepts = self.accepts();
        let withheld = matches!(self, Self::Withholding { .. })
            && binary_media_type(entry).is_some_and(|media_type| accepts.takes(media_type));
        let reason = if withheld {
            "the provider rejected a request that carried it".to_owned()
        } else {
            format!("this model {}", accepts.limitation())
        };
        format!("[{inner} not shown: {reason}. Do not load it again.]")
    }

    /// Fails with [`LlmAdapterError::InputRejected`] when the current run
    /// brought media this route cannot carry, naming every such entry. Reads
    /// no blob, so a request that cannot be sent fails before any I/O.
    pub fn reject_current_run_media(self, entries: &[ContextEntry]) -> LlmAdapterResult<()> {
        let (Self::Limited { model, accepts, .. } | Self::Withholding { model, accepts, .. }) =
            self
        else {
            return Ok(());
        };
        let mut entry_ids = Vec::new();
        let mut media_types = Vec::<&str>::new();
        for entry in entries {
            if self.treatment(entry) != MediaTreatment::Reject {
                continue;
            }
            entry_ids.push(entry.entry_id);
            let media_type = binary_media_type(entry).unwrap_or("media");
            if !media_types.contains(&media_type) {
                media_types.push(media_type);
            }
        }
        let limitation = accepts.limitation();
        let message = match entry_ids.len() {
            0 => return Ok(()),
            1 => format!(
                "{model} {limitation}, so the attached {} was not sent",
                media_types.join(", ")
            ),
            count => format!(
                "{model} {limitation}, so the {count} attachments ({}) were not sent",
                media_types.join(", ")
            ),
        };
        Err(LlmAdapterError::InputRejected { entry_ids, message })
    }
}

/// The route for a request on `model`: the input types recorded for the run
/// when known, else `fallback`, the adapter's default for its dialect. Known
/// input types override the fallback in both directions: a model known to
/// read PDFs gets them on a dialect that withholds them by default, and a
/// model known to read text only gets no media on a native dialect.
pub fn route_for<'a>(
    model: &'a str,
    input_types: Option<&BTreeSet<ModelInputType>>,
    fallback: MediaRoute<'a>,
    current_run: Option<RunId>,
) -> MediaRoute<'a> {
    let Some(types) = input_types else {
        return fallback;
    };
    match MediaInputs::from_input_types(types) {
        MediaInputs::ALL => MediaRoute::Native,
        accepts => MediaRoute::Limited {
            model,
            accepts,
            current_run,
        },
    }
}

/// The media a request carries, prepared before any entry is lowered so the
/// request can be held to the media budget as a whole. Which media is omitted
/// is a pure function of the entries, so retries send identical requests.
#[derive(Default)]
pub struct RequestMedia {
    prepared: HashMap<ContextEntryId, PreparedMedia>,
    omitted: HashSet<ContextEntryId>,
}

enum PreparedMedia {
    Image(ModelImage),
    Pdf(String),
}

impl PreparedMedia {
    fn encoded_len(&self) -> usize {
        match self {
            Self::Image(image) => image.base64.len(),
            Self::Pdf(base64) => base64.len(),
        }
    }
}

impl RequestMedia {
    /// Media the route omits or refuses is not part of the request: it is
    /// neither read nor counted against the budget.
    pub async fn prepare(
        blobs: &dyn BlobStore,
        entries: &[ContextEntry],
        route: MediaRoute<'_>,
    ) -> LlmAdapterResult<Self> {
        let mut media = Vec::new();
        for entry in entries {
            if route.treatment(entry) != MediaTreatment::Lower {
                continue;
            }
            let content = &entry.content;
            let Some(media_type) = binary_media_type(entry) else {
                continue;
            };
            let prepared = match crate::blob_io::image_media_type(Some(media_type)) {
                Some(mime) => {
                    PreparedMedia::Image(model_image(blobs, &content.content_ref, mime).await?)
                }
                None => PreparedMedia::Pdf(
                    crate::blob_io::read_base64(blobs, &content.content_ref).await?,
                ),
            };
            media.push((entry.entry_id, prepared));
        }
        let sizes = media
            .iter()
            .map(|(_, prepared)| prepared.encoded_len())
            .collect::<Vec<_>>();
        let omit = omission_count(&sizes);
        let mut request = Self::default();
        for (index, (entry_id, prepared)) in media.into_iter().enumerate() {
            if index < omit {
                request.omitted.insert(entry_id);
            } else {
                request.prepared.insert(entry_id, prepared);
            }
        }
        Ok(request)
    }

    /// The entry's media is left out of this request to keep it in budget.
    pub fn is_omitted(&self, entry: &ContextEntry) -> bool {
        self.omitted.contains(&entry.entry_id)
    }

    /// The image to send for `entry`, prepared or computed now.
    pub async fn image(
        &mut self,
        blobs: &dyn BlobStore,
        entry: &ContextEntry,
        mime: &str,
    ) -> LlmAdapterResult<ModelImage> {
        match self.prepared.remove(&entry.entry_id) {
            Some(PreparedMedia::Image(image)) => Ok(image),
            _ => model_image(blobs, &entry.content.content_ref, mime).await,
        }
    }

    /// The base64 PDF to send for `entry`, prepared or read now.
    pub async fn pdf_base64(
        &mut self,
        blobs: &dyn BlobStore,
        entry: &ContextEntry,
    ) -> LlmAdapterResult<String> {
        match self.prepared.remove(&entry.entry_id) {
            Some(PreparedMedia::Pdf(base64)) => Ok(base64),
            _ => crate::blob_io::read_base64(blobs, &entry.content.content_ref).await,
        }
    }
}

/// The text sent in place of media omitted to keep a request in budget:
/// `[image · ref:3f9a2c1d4e7b5a60 · omitted from this request to stay within
/// provider limits]`. The reference stays, so the model can still name it.
pub fn omission_placeholder(entry: &ContextEntry) -> String {
    let announcement = crate::blob_io::media_announcement(entry);
    match announcement.rsplit_once(" · ") {
        Some((head, _media_type)) => {
            format!("{head} · omitted from this request to stay within provider limits]")
        }
        None => announcement,
    }
}

/// How many of the oldest media items to omit, given each item's encoded
/// size in context order: the fewest that bring the rest within the budget,
/// rounded up to a whole chunk but never below the newest items that fit
/// (at least [`MIN_KEPT_MEDIA`] of them).
fn omission_count(sizes: &[usize]) -> usize {
    let total = sizes.len();
    let mut omit = total.saturating_sub(MAX_REQUEST_MEDIA_ITEMS);
    let mut bytes = sizes[omit..].iter().sum::<usize>();
    while bytes > MAX_REQUEST_MEDIA_BYTES && omit < total {
        bytes -= sizes[omit];
        omit += 1;
    }
    if omit == 0 {
        return 0;
    }
    omit.div_ceil(OMISSION_CHUNK)
        .saturating_mul(OMISSION_CHUNK)
        .min(total.saturating_sub(MIN_KEPT_MEDIA))
        .max(omit)
}

/// One image as the model receives it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelImage {
    /// Media type of the bytes sent, which differs from the stored type when
    /// the image was re-encoded.
    pub media_type: String,
    pub base64: String,
    /// Present when the image was downscaled.
    pub resize: Option<ImageResize>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImageResize {
    pub width: u32,
    pub height: u32,
    pub original_width: u32,
    pub original_height: u32,
}

impl ModelImage {
    /// The media announcement written before the image block, extended with
    /// the dimensions the model sees when the image was downscaled, so
    /// coordinate-based work can scale back to the source.
    pub fn announcement(&self, entry: &harness::ContextEntry) -> String {
        let announcement = crate::blob_io::media_announcement(entry);
        match (&self.resize, announcement.strip_suffix(']')) {
            (Some(resize), Some(head)) => format!(
                "{head} · shown at {}×{} of {}×{}]",
                resize.width, resize.height, resize.original_width, resize.original_height
            ),
            _ => announcement,
        }
    }
}

/// Read an image blob and return the copy to send to the model.
pub async fn model_image(
    blobs: &dyn BlobStore,
    blob_ref: &BlobRef,
    media_type: &str,
) -> LlmAdapterResult<ModelImage> {
    if let Some(cached) = cache().lock().expect("image cache lock").get(blob_ref) {
        return Ok(cached);
    }
    let bytes = blobs.read_bytes(blob_ref).await?;
    let (bytes, normalized) = tokio::task::spawn_blocking(move || {
        let normalized = normalize_image(&bytes);
        (bytes, normalized)
    })
    .await
    .map_err(|error| LlmAdapterError::InvalidProviderRequest {
        message: format!("image normalization for {blob_ref} did not complete: {error}"),
    })?;
    let normalized = match normalized {
        Ok(Some(normalized)) => normalized,
        Ok(None) => return Ok(passthrough(&bytes, media_type)),
        Err(error) => {
            // Admission accepted these bytes; the provider stays the judge of
            // an image the runtime cannot decode.
            tracing::warn!(%blob_ref, %error, "image normalization failed; sending original bytes");
            return Ok(passthrough(&bytes, media_type));
        }
    };
    let image = encoded(normalized);
    cache()
        .lock()
        .expect("image cache lock")
        .insert(blob_ref.clone(), image.clone());
    Ok(image)
}

/// The images that an API takes.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ImageRules {
    /// Longest side in pixels.
    pub max_side: u32,
    /// Any other format is sent as one of these two.
    pub png_or_jpeg: bool,
}

impl ImageRules {
    /// Those of every model that runs agents.
    pub(crate) const USUAL: Self = Self {
        max_side: MAX_IMAGE_SIDE,
        png_or_jpeg: false,
    };

    fn takes(self, format: ImageFormat, width: u32, height: u32) -> bool {
        width.max(height) <= self.max_side
            && (!self.png_or_jpeg || matches!(format, ImageFormat::Png | ImageFormat::Jpeg))
    }
}

/// The copy of an image to send for a direct model call, whose bytes are in memory. The
/// media type is what the bytes are, whatever they were called. `None` for bytes that are
/// no readable image.
pub(crate) async fn model_image_from_bytes(
    bytes: Vec<u8>,
    rules: ImageRules,
) -> Option<ModelImage> {
    tokio::task::spawn_blocking(move || {
        let format = image::guess_format(&bytes).ok()?;
        let media_type = crate::blob_io::image_media_type(Some(format.to_mime_type()))?;
        // Dimensions come from the header, so this refuses what isn't an image at all.
        ImageReader::with_format(Cursor::new(&bytes), format)
            .into_dimensions()
            .ok()?;
        match normalize_image_to(&bytes, rules) {
            Ok(Some(normalized)) => Some(encoded(normalized)),
            Ok(None) => Some(passthrough(&bytes, media_type)),
            Err(error) => {
                tracing::warn!(%error, "image normalization failed; sending original bytes");
                Some(passthrough(&bytes, media_type))
            }
        }
    })
    .await
    .ok()
    .flatten()
}

fn encoded(normalized: NormalizedImage) -> ModelImage {
    ModelImage {
        media_type: normalized.media_type.to_owned(),
        base64: base64::engine::general_purpose::STANDARD.encode(&normalized.bytes),
        resize: normalized.resize,
    }
}

fn passthrough(bytes: &[u8], media_type: &str) -> ModelImage {
    ModelImage {
        media_type: media_type.to_owned(),
        base64: base64::engine::general_purpose::STANDARD.encode(bytes),
        resize: None,
    }
}

#[derive(Debug)]
struct NormalizedImage {
    media_type: &'static str,
    bytes: Vec<u8>,
    resize: Option<ImageResize>,
}

/// The bounded copy of `bytes`, or `None` when the image already complies
/// and is sent unchanged. Dimensions come from the header, so a compliant
/// image is never decoded. An image whose header cannot be read is also left
/// to the provider.
///
/// Output is a pure function of the input: fixed filter, fixed encoder
/// settings, no timestamps or metadata.
fn normalize_image(bytes: &[u8]) -> image::ImageResult<Option<NormalizedImage>> {
    normalize_image_to(bytes, ImageRules::USUAL)
}

fn normalize_image_to(
    bytes: &[u8],
    rules: ImageRules,
) -> image::ImageResult<Option<NormalizedImage>> {
    let Some((format, (width, height))) = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()
        .and_then(|reader| Some((reader.format()?, reader.into_dimensions().ok()?)))
    else {
        return Ok(None);
    };
    if rules.takes(format, width, height) && bytes.len() <= MAX_IMAGE_BYTES {
        return Ok(None);
    }
    let reader = ImageReader::new(Cursor::new(bytes)).with_guessed_format()?;
    let lossless_source = reader.format() != Some(ImageFormat::Jpeg);
    // Animated GIFs decode to their first frame, which is what providers read.
    let mut decoder = reader.into_decoder()?;
    let orientation = decoder.orientation()?;
    let mut image = DynamicImage::from_decoder(decoder)?;
    image.apply_orientation(orientation);
    let (original_width, original_height) = image.dimensions();
    if original_width.max(original_height) > rules.max_side {
        image = image.resize(rules.max_side, rules.max_side, FilterType::Lanczos3);
    }

    let (media_type, bytes) = loop {
        if lossless_source {
            let png = encode_png(&image)?;
            if png.len() <= MAX_IMAGE_BYTES {
                break ("image/png", png);
            }
        }
        let jpeg = encode_jpeg(&image)?;
        if jpeg.len() <= MAX_IMAGE_BYTES || (image.width() <= 1 && image.height() <= 1) {
            break ("image/jpeg", jpeg);
        }
        // Pathological content can exceed the budget even at the pixel cap;
        // halving always converges.
        image = image.resize(
            (image.width() / 2).max(1),
            (image.height() / 2).max(1),
            FilterType::Lanczos3,
        );
    };
    let (width, height) = image.dimensions();
    let resize = (width != original_width || height != original_height).then_some(ImageResize {
        width,
        height,
        original_width,
        original_height,
    });
    Ok(Some(NormalizedImage {
        media_type,
        bytes,
        resize,
    }))
}

fn encode_png(image: &DynamicImage) -> image::ImageResult<Vec<u8>> {
    let mut bytes = Vec::new();
    let encoder =
        PngEncoder::new_with_quality(&mut bytes, CompressionType::Default, PngFilter::Adaptive);
    match image {
        DynamicImage::ImageLuma8(_)
        | DynamicImage::ImageLumaA8(_)
        | DynamicImage::ImageRgb8(_)
        | DynamicImage::ImageRgba8(_) => image.write_with_encoder(encoder)?,
        _ if image.color().has_alpha() => {
            DynamicImage::ImageRgba8(image.to_rgba8()).write_with_encoder(encoder)?
        }
        _ => DynamicImage::ImageRgb8(image.to_rgb8()).write_with_encoder(encoder)?,
    }
    Ok(bytes)
}

fn encode_jpeg(image: &DynamicImage) -> image::ImageResult<Vec<u8>> {
    let mut bytes = Vec::new();
    let encoder = JpegEncoder::new_with_quality(&mut bytes, JPEG_QUALITY);
    DynamicImage::ImageRgb8(flatten_onto_white(image)).write_with_encoder(encoder)?;
    Ok(bytes)
}

/// JPEG has no alpha channel; transparent pixels become white rather than
/// whatever color the transparent pixels happen to store.
fn flatten_onto_white(image: &DynamicImage) -> RgbImage {
    if !image.color().has_alpha() {
        return image.to_rgb8();
    }
    let rgba = image.to_rgba8();
    RgbImage::from_fn(rgba.width(), rgba.height(), |x, y| {
        let [r, g, b, a] = rgba.get_pixel(x, y).0;
        let blend = |channel: u8| {
            let alpha = u32::from(a);
            ((u32::from(channel) * alpha + 255 * (255 - alpha) + 127) / 255) as u8
        };
        image::Rgb([blend(r), blend(g), blend(b)])
    })
}

/// Worker-local cache of normalized copies, keyed by source blob. The
/// normalization spec is fixed for the life of the process, so the blob
/// alone identifies the output.
#[derive(Default)]
struct ImageCache {
    entries: HashMap<BlobRef, ModelImage>,
    order: VecDeque<BlobRef>,
    bytes: usize,
}

impl ImageCache {
    fn get(&mut self, blob_ref: &BlobRef) -> Option<ModelImage> {
        let image = self.entries.get(blob_ref)?.clone();
        if let Some(position) = self.order.iter().position(|key| key == blob_ref) {
            let key = self.order.remove(position).expect("cached key position");
            self.order.push_back(key);
        }
        Some(image)
    }

    fn insert(&mut self, blob_ref: BlobRef, image: ModelImage) {
        let size = image.base64.len();
        if size > CACHE_CAPACITY_BYTES || self.entries.contains_key(&blob_ref) {
            return;
        }
        while self.bytes + size > CACHE_CAPACITY_BYTES {
            let Some(evicted) = self.order.pop_front() else {
                break;
            };
            if let Some(image) = self.entries.remove(&evicted) {
                self.bytes -= image.base64.len();
            }
        }
        self.bytes += size;
        self.order.push_back(blob_ref.clone());
        self.entries.insert(blob_ref, image);
    }
}

fn cache() -> &'static Mutex<ImageCache> {
    static CACHE: OnceLock<Mutex<ImageCache>> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageEncoder, Rgba, RgbaImage};

    /// As the model reads it in a note about an entry.
    fn reference_of(entry: &ContextEntry) -> String {
        harness::content_refs::written_ref(
            &entry.content.content_ref,
            harness::media::media_preview_name(entry.preview.as_deref()).as_deref(),
            entry.content.media_type.as_deref(),
        )
    }

    fn png(width: u32, height: u32) -> Vec<u8> {
        let image = RgbaImage::from_fn(width, height, |x, y| {
            Rgba([(x % 256) as u8, (y % 256) as u8, ((x + y) % 256) as u8, 255])
        });
        let mut bytes = Vec::new();
        PngEncoder::new(&mut bytes)
            .write_image(&image, width, height, image::ExtendedColorType::Rgba8)
            .expect("encode png");
        bytes
    }

    fn jpeg(width: u32, height: u32) -> Vec<u8> {
        let image = RgbImage::from_fn(width, height, |x, y| {
            image::Rgb([(x % 256) as u8, (y % 256) as u8, 128])
        });
        let mut bytes = Vec::new();
        JpegEncoder::new_with_quality(&mut bytes, 90)
            .write_image(&image, width, height, image::ExtendedColorType::Rgb8)
            .expect("encode jpeg");
        bytes
    }

    /// Deterministic noise, which neither PNG nor JPEG compresses well.
    fn noise_png(width: u32, height: u32) -> Vec<u8> {
        let mut state = 0x2545_f491_u32;
        let image = RgbaImage::from_fn(width, height, |_, _| {
            let mut next = || {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                state as u8
            };
            Rgba([next(), next(), next(), next()])
        });
        let mut bytes = Vec::new();
        PngEncoder::new(&mut bytes)
            .write_image(&image, width, height, image::ExtendedColorType::Rgba8)
            .expect("encode png");
        bytes
    }

    fn image_entry(content_ref: BlobRef) -> harness::ContextEntry {
        harness::ContextEntry {
            entry_id: harness::ContextEntryId::new(1),
            key: None,
            kind: harness::ContextEntryKind::Message {
                role: harness::ContextMessageRole::User,
            },
            source: harness::ContextEntrySource::RunInput {
                run_id: harness::RunId::new(1),
                input_index: 0,
            },
            content: harness::ContentRef {
                content_ref,
                media_type: Some("image/png".to_owned()),
                provider_kind: None,
            },
            preview: Some("[image]".to_owned()),
            origin: None,
            provenance_ref: None,
            token_estimate: None,
            supersedes: None,
        }
    }

    fn dimensions(bytes: &[u8]) -> (u32, u32) {
        ImageReader::new(Cursor::new(bytes))
            .with_guessed_format()
            .expect("guess format")
            .into_dimensions()
            .expect("dimensions")
    }

    #[test]
    fn compliant_images_pass_through_unchanged() {
        assert!(
            normalize_image(&png(2000, 1200))
                .expect("normalize")
                .is_none()
        );
        assert!(
            normalize_image(&jpeg(640, 480))
                .expect("normalize")
                .is_none()
        );
    }

    #[test]
    fn undecodable_bytes_pass_through_unchanged() {
        assert!(
            normalize_image(b"not an image")
                .expect("normalize")
                .is_none()
        );
    }

    #[test]
    fn oversized_png_is_downscaled_within_the_cap() {
        // The incident's image: 2166 × 2464 px.
        let normalized = normalize_image(&png(2166, 2464))
            .expect("normalize")
            .expect("oversized image is normalized");
        assert_eq!(normalized.media_type, "image/png");
        let (width, height) = dimensions(&normalized.bytes);
        assert_eq!(height, MAX_IMAGE_SIDE);
        assert_eq!(width, 1758);
        assert!(normalized.bytes.len() <= MAX_IMAGE_BYTES);
        assert_eq!(
            normalized.resize,
            Some(ImageResize {
                width,
                height,
                original_width: 2166,
                original_height: 2464,
            })
        );
    }

    #[test]
    fn oversized_jpeg_stays_jpeg() {
        let normalized = normalize_image(&jpeg(4000, 1000))
            .expect("normalize")
            .expect("oversized image is normalized");
        assert_eq!(normalized.media_type, "image/jpeg");
        assert_eq!(dimensions(&normalized.bytes), (2000, 500));
    }

    #[test]
    fn image_over_the_byte_budget_is_reencoded_as_jpeg() {
        let source = noise_png(1600, 1600);
        assert!(
            source.len() > MAX_IMAGE_BYTES,
            "fixture must exceed the budget"
        );
        let normalized = normalize_image(&source)
            .expect("normalize")
            .expect("over-budget image is normalized");
        assert_eq!(normalized.media_type, "image/jpeg");
        assert!(normalized.bytes.len() <= MAX_IMAGE_BYTES);
        assert_eq!(normalized.resize, None);
    }

    #[test]
    fn normalization_is_deterministic() {
        let source = png(3000, 2000);
        let first = normalize_image(&source)
            .expect("normalize")
            .expect("normalized");
        let second = normalize_image(&source)
            .expect("normalize")
            .expect("normalized");
        assert_eq!(first.bytes, second.bytes);
    }

    #[test]
    fn transparency_flattens_onto_white() {
        let image = DynamicImage::ImageRgba8(RgbaImage::from_pixel(1, 1, Rgba([0, 0, 0, 0])));
        assert_eq!(
            flatten_onto_white(&image).get_pixel(0, 0).0,
            [255, 255, 255]
        );
    }

    #[test]
    fn announcement_names_the_shown_dimensions() {
        let image = ModelImage {
            media_type: "image/png".to_owned(),
            base64: String::new(),
            resize: Some(ImageResize {
                width: 2000,
                height: 1400,
                original_width: 4000,
                original_height: 2800,
            }),
        };
        let blob_ref = BlobRef::from_bytes(b"image");
        let entry = image_entry(blob_ref.clone());
        assert_eq!(
            image.announcement(&entry),
            format!(
                "[image · {} · image/png · shown at 2000×1400 of 4000×2800]",
                harness::content_refs::written_ref(&blob_ref, None, Some("image/png"))
            )
        );
    }

    #[test]
    fn requests_within_budget_omit_nothing() {
        assert_eq!(omission_count(&[]), 0);
        assert_eq!(omission_count(&[1024; MAX_REQUEST_MEDIA_ITEMS]), 0);
    }

    #[test]
    fn omission_drops_the_oldest_media_in_whole_chunks() {
        // One item over the count limit omits a whole chunk of the oldest.
        assert_eq!(omission_count(&[1024; MAX_REQUEST_MEDIA_ITEMS + 1]), 10);
        // The cut holds until the next chunk is needed.
        assert_eq!(omission_count(&[1024; MAX_REQUEST_MEDIA_ITEMS + 10]), 10);
        assert_eq!(omission_count(&[1024; MAX_REQUEST_MEDIA_ITEMS + 11]), 20);
    }

    #[test]
    fn an_oversized_batch_keeps_its_newest_items() {
        // Eight 5 MiB images exceed the byte budget: the oldest go first, and
        // rounding to a chunk never drops the newest items that fit.
        let sizes = [5 * 1024 * 1024; 8];
        let omit = omission_count(&sizes);
        assert_eq!(omit, 4);
        assert!(sizes[omit..].iter().sum::<usize>() <= MAX_REQUEST_MEDIA_BYTES);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn request_media_omits_the_oldest_and_keeps_the_rest_prepared() {
        let blobs = harness::storage::InMemoryBlobStore::new();
        let png = {
            let mut bytes = Vec::new();
            PngEncoder::new(&mut bytes)
                .write_image(&[0, 0, 0, 255], 1, 1, image::ExtendedColorType::Rgba8)
                .expect("encode png");
            bytes
        };
        let mut entries = Vec::new();
        for index in 0..MAX_REQUEST_MEDIA_ITEMS + 1 {
            let mut bytes = png.clone();
            bytes.extend((index as u32).to_le_bytes());
            let blob_ref = blobs.put_bytes(bytes).await.expect("store");
            let mut entry = image_entry(blob_ref);
            entry.entry_id = ContextEntryId::new(index as u64 + 1);
            entries.push(entry);
        }

        let mut media = RequestMedia::prepare(&blobs, &entries, MediaRoute::Native)
            .await
            .expect("prepare");

        let omitted = entries
            .iter()
            .filter(|entry| media.is_omitted(entry))
            .map(|entry| entry.entry_id.as_u64())
            .collect::<Vec<_>>();
        assert_eq!(omitted, (1..=10).collect::<Vec<_>>());
        let newest = entries.last().expect("newest");
        let image = media
            .image(&blobs, newest, "image/png")
            .await
            .expect("prepared image");
        assert_eq!(image.media_type, "image/png");
        assert!(
            omission_placeholder(&entries[0])
                .ends_with(" · omitted from this request to stay within provider limits]")
        );
    }

    const TEXT_ONLY: MediaRoute<'static> = MediaRoute::Limited {
        model: "text-model",
        accepts: MediaInputs::TEXT_ONLY,
        current_run: Some(harness::RunId::new(2)),
    };

    const IMAGES_ONLY: MediaRoute<'static> = MediaRoute::Limited {
        model: "image-model",
        accepts: MediaInputs::IMAGES,
        current_run: Some(harness::RunId::new(2)),
    };

    fn run_input(run: u64) -> harness::ContextEntrySource {
        harness::ContextEntrySource::RunInput {
            run_id: harness::RunId::new(run),
            input_index: 0,
        }
    }

    fn steering(run: u64) -> harness::ContextEntrySource {
        harness::ContextEntrySource::Steering {
            run_id: harness::RunId::new(run),
            steering_id: harness::SteeringId::new(1),
            input_index: 0,
        }
    }

    /// A media entry whose blob is in no store.
    fn media_entry(
        id: u64,
        source: harness::ContextEntrySource,
        media_type: &str,
        preview: &str,
    ) -> ContextEntry {
        let mut entry = image_entry(BlobRef::from_bytes(format!("media {id}").as_bytes()));
        entry.entry_id = ContextEntryId::new(id);
        entry.source = source;
        entry.content.media_type = Some(media_type.to_owned());
        entry.preview = Some(preview.to_owned());
        entry
    }

    #[test]
    fn a_text_only_route_refuses_only_media_the_current_run_brought() {
        let image = |source| media_entry(1, source, "image/png", "[image]");
        let pdf = |source| media_entry(1, source, "application/pdf", "[document: a.pdf]");
        let tool = |run| harness::ContextEntrySource::Tool {
            run_id: harness::RunId::new(run),
            turn_id: harness::TurnId::new(1),
            batch_id: None,
        };
        for (entry, expected) in [
            (image(run_input(2)), MediaTreatment::Reject),
            (pdf(run_input(2)), MediaTreatment::Reject),
            // Steering never takes down the run that it joins.
            (image(steering(2)), MediaTreatment::Omit),
            (pdf(steering(2)), MediaTreatment::Omit),
            (image(run_input(1)), MediaTreatment::Omit),
            (pdf(run_input(1)), MediaTreatment::Omit),
            (image(steering(1)), MediaTreatment::Omit),
            (image(tool(1)), MediaTreatment::Omit),
            (pdf(tool(2)), MediaTreatment::Omit),
            (
                image(harness::ContextEntrySource::ContextEdit),
                MediaTreatment::Omit,
            ),
            // Text lowers as text whoever brought it, documents included.
            (
                media_entry(1, run_input(2), "text/plain", "hello"),
                MediaTreatment::Lower,
            ),
            (
                media_entry(1, run_input(2), "text/markdown", "[document: notes.md]"),
                MediaTreatment::Lower,
            ),
        ] {
            assert_eq!(TEXT_ONLY.treatment(&entry), expected, "{entry:?}");
            assert_eq!(MediaRoute::Native.treatment(&entry), MediaTreatment::Lower);
        }
    }

    #[test]
    fn a_text_only_request_outside_a_run_refuses_nothing() {
        let route = MediaRoute::text_only("text-model", None);
        let entries = [
            media_entry(1, run_input(2), "image/png", "[image]"),
            media_entry(2, steering(2), "application/pdf", "[document: a.pdf]"),
        ];
        for entry in &entries {
            assert_eq!(route.treatment(entry), MediaTreatment::Omit);
        }
        assert!(route.reject_current_run_media(&entries).is_ok());
    }

    #[test]
    fn the_refusal_names_the_model_and_what_was_attached() {
        let refusal = |entries: &[ContextEntry]| match TEXT_ONLY.reject_current_run_media(entries) {
            Err(LlmAdapterError::InputRejected { entry_ids, message }) => (
                entry_ids.iter().map(|id| id.as_u64()).collect::<Vec<_>>(),
                message,
            ),
            other => panic!("expected a refusal, got {other:?}"),
        };
        let history = media_entry(1, run_input(1), "image/png", "[image]");
        let image = media_entry(2, run_input(2), "image/png", "[image]");
        let second_image = media_entry(3, run_input(2), "image/png", "[image]");
        let pdf = media_entry(4, run_input(2), "application/pdf", "[document: a.pdf]");

        assert!(
            TEXT_ONLY
                .reject_current_run_media(std::slice::from_ref(&history))
                .is_ok()
        );
        assert_eq!(
            refusal(&[history.clone(), image.clone()]),
            (
                vec![2],
                "text-model accepts text only, so the attached image/png was not sent".to_owned()
            )
        );
        assert_eq!(
            refusal(&[history, image.clone(), second_image.clone(), pdf.clone()]),
            (
                vec![2, 3, 4],
                "text-model accepts text only, so the 3 attachments (image/png, application/pdf) \
                 were not sent"
                    .to_owned()
            )
        );
        assert!(
            MediaRoute::Native
                .reject_current_run_media(&[image, second_image, pdf])
                .is_ok()
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn media_a_route_does_not_send_is_neither_read_nor_budgeted() {
        // No blob is stored: reading any of them would fail the preparation.
        let blobs = harness::storage::InMemoryBlobStore::new();
        let entries = (1..=MAX_REQUEST_MEDIA_ITEMS as u64 + 1)
            .map(|id| media_entry(id, run_input(1), "image/png", "[image]"))
            .chain([media_entry(
                900,
                run_input(2),
                "application/pdf",
                "[document: a.pdf]",
            )])
            .collect::<Vec<_>>();

        let media = RequestMedia::prepare(&blobs, &entries, TEXT_ONLY)
            .await
            .expect("prepare");

        assert!(entries.iter().all(|entry| !media.is_omitted(entry)));
        assert!(media.prepared.is_empty());
    }

    #[test]
    fn a_route_without_pdfs_keeps_images_and_omits_or_refuses_pdfs() {
        let image = |source| media_entry(1, source, "image/png", "[image]");
        let pdf = |source| media_entry(1, source, "application/pdf", "[document: a.pdf]");
        let tool = |run| harness::ContextEntrySource::Tool {
            run_id: harness::RunId::new(run),
            turn_id: harness::TurnId::new(1),
            batch_id: None,
        };
        for (entry, expected) in [
            (image(run_input(2)), MediaTreatment::Lower),
            (image(steering(2)), MediaTreatment::Lower),
            (image(run_input(1)), MediaTreatment::Lower),
            (image(tool(2)), MediaTreatment::Lower),
            (pdf(run_input(2)), MediaTreatment::Reject),
            (pdf(steering(2)), MediaTreatment::Omit),
            (pdf(run_input(1)), MediaTreatment::Omit),
            (pdf(steering(1)), MediaTreatment::Omit),
            (pdf(tool(2)), MediaTreatment::Omit),
            (
                pdf(harness::ContextEntrySource::ContextEdit),
                MediaTreatment::Omit,
            ),
            (
                media_entry(1, run_input(2), "text/markdown", "[document: notes.md]"),
                MediaTreatment::Lower,
            ),
        ] {
            assert_eq!(IMAGES_ONLY.treatment(&entry), expected, "{entry:?}");
        }

        // Outside a run, as in compaction, every PDF is omitted.
        let no_run = MediaRoute::Limited {
            model: "image-model",
            accepts: MediaInputs::IMAGES,
            current_run: None,
        };
        assert_eq!(no_run.treatment(&pdf(run_input(2))), MediaTreatment::Omit);
        assert_eq!(
            no_run.treatment(&image(run_input(2))),
            MediaTreatment::Lower
        );
    }

    #[test]
    fn a_route_without_pdfs_names_what_it_does_not_take() {
        let image = media_entry(1, run_input(2), "image/png", "[image]");
        let pdf = media_entry(2, run_input(2), "application/pdf", "[document: a.pdf]");
        let second_pdf = media_entry(3, run_input(2), "application/pdf", "[document: b.pdf]");

        match IMAGES_ONLY.reject_current_run_media(&[image.clone(), pdf.clone()]) {
            Err(LlmAdapterError::InputRejected { entry_ids, message }) => {
                assert_eq!(entry_ids, [ContextEntryId::new(2)]);
                assert_eq!(
                    message,
                    "image-model does not accept PDFs, so the attached application/pdf was \
                     not sent"
                );
            }
            other => panic!("expected a refusal, got {other:?}"),
        }
        match IMAGES_ONLY.reject_current_run_media(&[pdf.clone(), image.clone(), second_pdf]) {
            Err(LlmAdapterError::InputRejected { entry_ids, message }) => {
                assert_eq!(entry_ids, [ContextEntryId::new(2), ContextEntryId::new(3)]);
                assert_eq!(
                    message,
                    "image-model does not accept PDFs, so the 2 attachments (application/pdf) \
                     were not sent"
                );
            }
            other => panic!("expected a refusal, got {other:?}"),
        }
        assert!(
            IMAGES_ONLY
                .reject_current_run_media(std::slice::from_ref(&image))
                .is_ok()
        );

        let handle = reference_of(&pdf);
        assert_eq!(
            IMAGES_ONLY.omission_note(&pdf),
            format!(
                "[document: a.pdf · {handle} · application/pdf not shown: this model does not \
                 accept PDFs. Do not load it again.]"
            )
        );
        assert_eq!(
            TEXT_ONLY.omission_note(&pdf),
            format!(
                "[document: a.pdf · {handle} · application/pdf not shown: this model accepts \
                 text only. Do not load it again.]"
            )
        );
    }

    #[test]
    fn known_input_types_choose_the_route() {
        use harness::ModelInputType::{Image, Pdf, Text};
        let run = Some(harness::RunId::new(2));
        let known = |types: &[ModelInputType]| types.iter().copied().collect::<BTreeSet<_>>();
        let limited = |accepts| MediaRoute::Limited {
            model: "m",
            accepts,
            current_run: run,
        };
        let text_only_fallback = MediaRoute::text_only("m", run);

        // Unknown input types keep the adapter's fallback.
        assert_eq!(
            route_for("m", None, MediaRoute::Native, run),
            MediaRoute::Native
        );
        assert_eq!(
            route_for("m", None, text_only_fallback, run),
            text_only_fallback
        );
        // Known input types replace it in both directions.
        for fallback in [MediaRoute::Native, text_only_fallback, IMAGES_ONLY] {
            assert_eq!(
                route_for("m", Some(&known(&[Text, Image, Pdf])), fallback, run),
                MediaRoute::Native
            );
            assert_eq!(
                route_for("m", Some(&known(&[Text, Image])), fallback, run),
                limited(MediaInputs::IMAGES)
            );
            assert_eq!(
                route_for("m", Some(&known(&[Text, Pdf])), fallback, run),
                limited(MediaInputs {
                    images: false,
                    pdfs: true,
                })
            );
            assert_eq!(
                route_for("m", Some(&known(&[Text])), fallback, run),
                limited(MediaInputs::TEXT_ONLY)
            );
        }
    }

    #[test]
    fn omission_note_says_not_to_retry() {
        let image = media_entry(1, run_input(1), "image/png", "[image]");
        let handle = reference_of(&image);
        let pdfs_only = MediaRoute::Limited {
            model: "pdf-model",
            accepts: MediaInputs {
                images: false,
                pdfs: true,
            },
            current_run: None,
        };
        assert_eq!(
            pdfs_only.omission_note(&image),
            format!(
                "[image · {handle} · image/png not shown: this model does not accept images. Do \
                 not load it again.]"
            )
        );
        // The note is a pure function of the entry and the route.
        assert_eq!(
            pdfs_only.omission_note(&image),
            pdfs_only.omission_note(&image)
        );
    }

    #[test]
    fn withheld_history_media_omits_all_but_the_current_runs_own() {
        let image = |source| media_entry(1, source, "image/png", "[image]");
        let pdf = |source| media_entry(1, source, "application/pdf", "[document: a.pdf]");
        let tool = |run| harness::ContextEntrySource::Tool {
            run_id: harness::RunId::new(run),
            turn_id: harness::TurnId::new(1),
            batch_id: None,
        };
        let run = Some(harness::RunId::new(2));
        let native = MediaRoute::Native.with_history_media(HistoryMedia::Withheld, "m", run);
        let images_only = IMAGES_ONLY.with_history_media(HistoryMedia::Withheld, "m", run);
        for (entry, on_native, on_images_only) in [
            // The current run's own media is treated as before.
            (
                image(run_input(2)),
                MediaTreatment::Lower,
                MediaTreatment::Lower,
            ),
            (
                pdf(run_input(2)),
                MediaTreatment::Lower,
                MediaTreatment::Reject,
            ),
            // Everything else is withheld, also what steered it.
            (
                image(steering(2)),
                MediaTreatment::Omit,
                MediaTreatment::Omit,
            ),
            (image(tool(2)), MediaTreatment::Omit, MediaTreatment::Omit),
            (
                image(run_input(1)),
                MediaTreatment::Omit,
                MediaTreatment::Omit,
            ),
            (pdf(tool(1)), MediaTreatment::Omit, MediaTreatment::Omit),
            (
                image(harness::ContextEntrySource::ContextEdit),
                MediaTreatment::Omit,
                MediaTreatment::Omit,
            ),
            // Text is never media.
            (
                media_entry(1, tool(1), "text/markdown", "[document: notes.md]"),
                MediaTreatment::Lower,
                MediaTreatment::Lower,
            ),
        ] {
            assert_eq!(native.treatment(&entry), on_native, "{entry:?}");
            assert_eq!(images_only.treatment(&entry), on_images_only, "{entry:?}");
        }
        assert_eq!(
            MediaRoute::Native.with_history_media(HistoryMedia::Sent, "m", run),
            MediaRoute::Native
        );
    }

    #[test]
    fn withheld_media_the_model_may_read_names_the_rejection() {
        let image = media_entry(1, run_input(1), "image/png", "[image]");
        let pdf = media_entry(2, run_input(1), "application/pdf", "[document: a.pdf]");
        let withholding =
            IMAGES_ONLY.with_history_media(HistoryMedia::Withheld, "m", Some(RunId::new(2)));
        let handle = reference_of;
        assert_eq!(
            withholding.omission_note(&image),
            format!(
                "[image · {} · image/png not shown: the provider rejected a request that \
                 carried it. Do not load it again.]",
                handle(&image)
            )
        );
        assert_eq!(
            withholding.omission_note(&pdf),
            IMAGES_ONLY.omission_note(&pdf),
            "media the route never takes keeps its reason"
        );
    }

    #[test]
    fn only_history_media_a_route_sends_can_be_withheld() {
        let tool = harness::ContextEntrySource::Tool {
            run_id: harness::RunId::new(2),
            turn_id: harness::TurnId::new(1),
            batch_id: None,
        };
        let tool_image = media_entry(1, tool.clone(), "image/png", "[image]");
        let tool_pdf = media_entry(2, tool, "application/pdf", "[document: a.pdf]");
        let own_image = media_entry(3, run_input(2), "image/png", "[image]");
        let run = Some(harness::RunId::new(2));
        let native = MediaRoute::Native;

        assert!(native.sends_history_media(std::slice::from_ref(&tool_image), run));
        assert!(native.sends_history_media(std::slice::from_ref(&tool_pdf), run));
        // The run's own media is not history, whatever the route.
        assert!(!native.sends_history_media(std::slice::from_ref(&own_image), run));
        // A route that already omits it sends nothing to withhold.
        assert!(!TEXT_ONLY.sends_history_media(std::slice::from_ref(&tool_image), run));
        assert!(!IMAGES_ONLY.sends_history_media(std::slice::from_ref(&tool_pdf), run));
        assert!(IMAGES_ONLY.sends_history_media(&[tool_pdf, tool_image.clone()], run));
        assert!(
            !native
                .with_history_media(HistoryMedia::Withheld, "m", run)
                .sends_history_media(&[tool_image, own_image], run)
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_route_without_pdfs_prepares_images_and_never_reads_pdfs() {
        let blobs = harness::storage::InMemoryBlobStore::new();
        let mut image = image_entry(blobs.put_bytes(png(1, 1)).await.expect("store"));
        image.source = run_input(1);
        // Not stored: reading it would fail the preparation.
        let pdf = media_entry(2, run_input(1), "application/pdf", "[document: a.pdf]");

        let media = RequestMedia::prepare(&blobs, &[image.clone(), pdf.clone()], IMAGES_ONLY)
            .await
            .expect("prepare");

        assert!(matches!(
            media.prepared.get(&image.entry_id),
            Some(PreparedMedia::Image(_))
        ));
        assert!(!media.prepared.contains_key(&pdf.entry_id));
        assert!(!media.is_omitted(&pdf));
    }

    #[test]
    fn cache_evicts_least_recently_used_entries() {
        let entry = |size: usize| ModelImage {
            media_type: "image/png".to_owned(),
            base64: "a".repeat(size),
            resize: None,
        };
        let mut cache = ImageCache::default();
        let third = CACHE_CAPACITY_BYTES / 3;
        cache.insert(BlobRef::from_bytes(b"a"), entry(third));
        cache.insert(BlobRef::from_bytes(b"b"), entry(third));
        cache.insert(BlobRef::from_bytes(b"c"), entry(third));
        assert!(cache.get(&BlobRef::from_bytes(b"a")).is_some());
        cache.insert(BlobRef::from_bytes(b"d"), entry(third));
        assert!(cache.get(&BlobRef::from_bytes(b"a")).is_some());
        assert!(cache.get(&BlobRef::from_bytes(b"b")).is_none());
        assert!(cache.bytes <= CACHE_CAPACITY_BYTES);
    }
}
