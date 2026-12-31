//! Native OpenAI Images API client.
//!
//! API reference:
//! - <https://developers.openai.com/api/reference/resources/images>

use crate::error::{ConfigurationError, LlmApiError};
use crate::transport::EndpointOverride;
use crate::transport::bearer::BearerApi;
use reqwest::multipart::{Form, Part};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use super::config::Config;

pub const API_KIND: &str = "openai:images";
/// One image of the best quality is over 10 MB of base64, next to an edit state of
/// about the same size, and one request may ask for ten.
const MAX_RESPONSE_BYTES: usize = 256 * 1024 * 1024;

#[derive(Clone, Debug)]
pub struct Client(BearerApi);

impl Client {
    pub fn new(config: Config) -> Result<Self, LlmApiError> {
        config.api(API_KIND).map(Self)
    }

    pub async fn generate(
        &self,
        request: &ImageRequest,
        auth: Option<crate::RequestAuth<'_>>,
        endpoint: Option<&EndpointOverride>,
    ) -> Result<Images, LlmApiError> {
        let request = self
            .0
            .post("images/generations", auth, endpoint)?
            .json(request);
        self.0.send(request, MAX_RESPONSE_BYTES).await?.parse()
    }

    /// Edits `images`. The transparent parts of `mask` say where the first may change.
    pub async fn edit(
        &self,
        request: ImageRequest,
        images: Vec<ImageFile>,
        mask: Option<ImageFile>,
        auth: Option<crate::RequestAuth<'_>>,
        endpoint: Option<&EndpointOverride>,
    ) -> Result<Images, LlmApiError> {
        let mut form = Form::new()
            .text("model", request.model)
            .text("prompt", request.prompt);
        for (name, value) in [
            ("n", request.n.map(|n| n.to_string())),
            ("size", request.size),
            ("quality", request.quality),
            ("background", request.background),
            ("output_format", request.output_format),
        ] {
            if let Some(value) = value {
                form = form.text(name, value);
            }
        }
        for image in images {
            form = form.part("image[]", image.part()?);
        }
        if let Some(mask) = mask {
            form = form.part("mask", mask.part()?);
        }
        let request = self.0.post("images/edits", auth, endpoint)?.multipart(form);
        self.0.send(request, MAX_RESPONSE_BYTES).await?.parse()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct ImageRequest {
    pub model: String,
    pub prompt: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub n: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quality: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub background: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_format: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageFile {
    pub bytes: Vec<u8>,
    pub filename: String,
    pub mime: String,
}

impl ImageFile {
    fn part(self) -> Result<Part, LlmApiError> {
        Part::bytes(self.bytes)
            .file_name(self.filename)
            .mime_str(&self.mime)
            .map_err(|error| ConfigurationError::new(format!("invalid image MIME: {error}")).into())
    }
}

/// An answer without its raw JSON, which would hold every image once more.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct Images {
    pub data: Vec<Image>,
    #[serde(default)]
    pub usage: Option<Value>,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct Image {
    #[serde(default)]
    pub b64_json: Option<String>,
}
