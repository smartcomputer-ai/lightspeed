//! Native OpenRouter Decisions API client.
//!
//! API reference:
//! - <https://openrouter.ai/docs/guides/features/decisions>

use crate::error::LlmApiError;
use crate::transport::bearer::BearerApi;
use crate::transport::{ApiResponse, EndpointOverride};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

pub use super::Config;

pub const API_KIND: &str = "openrouter:decisions";
const MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;

#[derive(Clone, Debug)]
pub struct Client(BearerApi);

impl Client {
    pub fn new(config: Config) -> Result<Self, LlmApiError> {
        config.api(API_KIND).map(Self)
    }

    pub async fn create(
        &self,
        request: &CreateDecisionRequest,
        auth: Option<crate::RequestAuth<'_>>,
        endpoint: Option<&EndpointOverride>,
    ) -> Result<ApiResponse<Decision>, LlmApiError> {
        let request = self.0.post("decisions", auth, endpoint)?.json(request);
        self.0.send(request, MAX_RESPONSE_BYTES).await?.response()
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct CreateDecisionRequest {
    pub model: String,
    /// Strings and [`image_part`]s. An object is read as a part by its `type`, which can
    /// make a provider fetch an address, so data from others belongs in a string.
    pub state: Vec<Value>,
    /// By a key that some providers limit to 64 letters, digits, `_` and `-`.
    pub questions: BTreeMap<String, Question>,
}

/// An image in `state`, as a data URL.
pub fn image_part(url: String) -> Value {
    serde_json::json!({ "type": "image_url", "image_url": { "url": url } })
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Question {
    Noul {
        instructions: String,
    },
    Choice {
        instructions: String,
        criteria: BTreeMap<String, Option<String>>,
    },
    Score {
        instructions: String,
        criteria: Vec<String>,
    },
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct Decision {
    pub answers: BTreeMap<String, Answer>,
    #[serde(default)]
    pub usage: Option<Value>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Answer {
    Noul {
        noul: f64,
    },
    Choice {
        choice: String,
        #[serde(default)]
        probabilities: Option<BTreeMap<String, f64>>,
    },
    Score {
        score: f64,
        /// By the position of the level, counted from 0.
        #[serde(default)]
        probabilities: Option<BTreeMap<String, f64>>,
    },
    Refusal,
    #[serde(other)]
    Unknown,
}
