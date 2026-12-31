//! Native OpenAI Decisions API client.
//!
//! API reference:
//! - <https://developers.openai.com/api/reference/resources/decisions/methods/create>

use crate::error::LlmApiError;
use crate::transport::bearer::BearerApi;
use crate::transport::{ApiResponse, EndpointOverride};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

pub use super::config::Config;

pub const API_KIND: &str = "openai:decisions";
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
    pub input: Vec<InputMessage>,
    pub questions: Vec<Question>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct InputMessage {
    pub role: String,
    pub content: Vec<InputContent>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum InputContent {
    InputText {
        text: String,
    },
    /// An object or an array. The API takes no other JSON value.
    InputJson {
        data: Value,
    },
    InputImage {
        image_url: String,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Question {
    Predicate {
        name: String,
        instructions: String,
    },
    Choice {
        name: String,
        instructions: String,
        choices: Vec<Choice>,
    },
    Score {
        name: String,
        instructions: String,
        levels: Vec<Level>,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Choice {
    pub value: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Level {
    pub label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct Decision {
    pub answers: Vec<Answer>,
    #[serde(default)]
    pub usage: Option<Value>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Answer {
    Predicate {
        name: Option<String>,
        probability: f64,
    },
    Choice {
        name: Option<String>,
        choice: String,
        #[serde(default)]
        probabilities: Option<Vec<ChoiceProbability>>,
    },
    Score {
        name: Option<String>,
        score: f64,
        #[serde(default)]
        probabilities: Option<Vec<LevelProbability>>,
    },
    Refusal {
        name: Option<String>,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct ChoiceProbability {
    pub value: String,
    pub probability: f64,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct LevelProbability {
    /// The position of the level, counted from 0.
    pub value: usize,
    pub probability: f64,
}
