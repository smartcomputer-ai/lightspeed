//! Native OpenRouter Images API client.
//!
//! API reference:
//! - <https://openrouter.ai/docs/api/api-reference/images/generate-an-image>

use crate::error::LlmApiError;
use crate::transport::EndpointOverride;
use crate::transport::bearer::BearerApi;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use super::Config;

pub const API_KIND: &str = "openrouter:images";
/// One large image is over 10 MB of base64, and one request may ask for ten.
const MAX_RESPONSE_BYTES: usize = 256 * 1024 * 1024;

#[derive(Clone, Debug)]
pub struct Client(BearerApi);

impl Client {
    pub fn new(config: Config) -> Result<Self, LlmApiError> {
        config.api(API_KIND).map(Self)
    }

    pub async fn create(
        &self,
        request: &ImageRequest,
        auth: Option<crate::RequestAuth<'_>>,
        endpoint: Option<&EndpointOverride>,
    ) -> Result<Images, LlmApiError> {
        let request = self.0.post("images", auth, endpoint)?.json(request);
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
    pub aspect_ratio: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolution: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quality: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub background: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_format: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seed: Option<i64>,
    /// Images to edit or to follow, each an `image_url` part with a data URL.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub input_references: Vec<Value>,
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
    #[serde(default)]
    pub media_type: Option<String>,
}
