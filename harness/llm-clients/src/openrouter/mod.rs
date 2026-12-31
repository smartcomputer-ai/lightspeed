//! OpenRouter's own APIs. Its chat API is the one of `openai::completions`.

pub mod decisions;
pub mod images;

use crate::error::LlmApiError;
use crate::transport::HttpClientConfig;
use crate::transport::bearer::BearerApi;
use reqwest::header::HeaderMap;

const DEFAULT_BASE_URL: &str = "https://openrouter.ai/api/v1";

#[derive(Clone, Debug, PartialEq)]
pub struct Config {
    /// Default API key for every request. `None` builds a client that can only send
    /// requests carrying a per-request key.
    pub api_key: Option<String>,
    pub base_url: String,
    pub http: HttpClientConfig,
}

impl Config {
    pub fn new(api_key: impl Into<String>) -> Self {
        let mut config = Self::without_api_key();
        config.api_key = Some(api_key.into());
        config
    }

    pub fn without_api_key() -> Self {
        Self {
            api_key: None,
            base_url: DEFAULT_BASE_URL.to_owned(),
            http: HttpClientConfig::default(),
        }
    }

    fn api(self, api_kind: &'static str) -> Result<BearerApi, LlmApiError> {
        BearerApi::new(
            api_kind,
            &self.base_url,
            self.api_key.as_deref(),
            HeaderMap::new(),
            self.http,
        )
    }
}
