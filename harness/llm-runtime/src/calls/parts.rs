//! Content as every API takes it: text, images and PDFs.

use base64::Engine as _;

use super::{Call, InputFile, InputPart, ModelCallError};
use crate::media::{ImageRules, MediaInputs, ModelImage, model_image_from_bytes};

pub(super) enum Part {
    Text(String),
    Image(ModelImage),
    Pdf { name: String, base64: String },
}

impl ModelImage {
    pub(super) fn data_url(&self) -> String {
        data_url(&self.media_type, &self.base64)
    }
}

pub(super) fn data_url(media_type: &str, base64: &str) -> String {
    format!("data:{media_type};base64,{base64}")
}

pub(super) fn base64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

impl Call<'_> {
    /// The media the model takes: what is known about it, or else what its API takes.
    pub(super) fn media_inputs(&self, api: MediaInputs) -> MediaInputs {
        self.facts.input_types.as_ref().map_or(api, |types| {
            MediaInputs::from_input_types(&types.iter().copied().collect())
        })
    }

    /// Reads one part. A file that the model doesn't take is refused by its type.
    pub(super) async fn part(
        &self,
        index: usize,
        part: InputPart,
        takes: MediaInputs,
        images: ImageRules,
    ) -> Result<Part, ModelCallError> {
        let file = match part {
            InputPart::Text(text) => return Ok(Part::Text(text)),
            InputPart::Json(value) => return Ok(Part::Text(value.to_string())),
            InputPart::File(file) => file,
        };
        let field = format!("input.content[{index}]");
        let media_type = essence(&file.media_type);
        let refused = |reason: String| ModelCallError::invalid_request(format!("{field} {reason}"));
        if file.bytes.is_empty() {
            return Err(refused("is an empty file".to_owned()));
        }
        // Many kinds of text have a type of their own, so the bytes say whether it is one.
        let is_media = ["image/", "audio/", "video/"]
            .iter()
            .any(|kind| media_type.starts_with(kind))
            && media_type != "image/svg+xml";
        if !is_media && media_type != "application/pdf" {
            return match String::from_utf8(file.bytes) {
                Ok(text) if !text.contains('\0') => Ok(Part::Text(match file.name {
                    Some(name) => format!("[document: {name}]\n\n{text}"),
                    None => text,
                })),
                _ => Err(refused(format!(
                    "is {media_type}, but no text in UTF-8. {} takes {}",
                    self.route.model,
                    names(takes)
                ))),
            };
        }
        let is_image = crate::blob_io::image_media_type(Some(&media_type)).is_some();
        if !(is_image || media_type == "application/pdf") || !takes.takes(&media_type) {
            return Err(refused(format!(
                "is {media_type}. {} takes {}",
                self.route.model,
                names(takes)
            )));
        }
        if is_image {
            return model_image_from_bytes(file.bytes, images)
                .await
                .map(Part::Image)
                .ok_or_else(|| {
                    refused(format!(
                        "is no readable image, although it is called {media_type}"
                    ))
                });
        }
        Ok(Part::Pdf {
            name: file.name.unwrap_or_else(|| "document.pdf".to_owned()),
            base64: base64(&file.bytes),
        })
    }
}

/// The type without parameters, such as a character set.
pub(super) fn essence(media_type: &str) -> String {
    let essence = media_type.split(';').next().unwrap_or(media_type);
    match essence.trim().to_ascii_lowercase().as_str() {
        "image/jpg" => "image/jpeg".to_owned(),
        essence => essence.to_owned(),
    }
}

fn names(takes: MediaInputs) -> &'static str {
    match (takes.images, takes.pdfs) {
        (true, true) => "text, images (PNG, JPEG, WebP, GIF) and PDFs",
        (true, false) => "text and images (PNG, JPEG, WebP, GIF)",
        (false, true) => "text and PDFs",
        (false, false) => "only text",
    }
}

/// The types of the images that an image model edits or follows.
pub(super) fn picture_type(file: &InputFile) -> Option<&'static str> {
    match image::guess_format(&file.bytes).ok()? {
        image::ImageFormat::Png => Some("image/png"),
        image::ImageFormat::Jpeg => Some("image/jpeg"),
        image::ImageFormat::WebP => Some("image/webp"),
        _ => None,
    }
}
