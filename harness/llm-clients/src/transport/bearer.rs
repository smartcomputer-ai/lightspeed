//! One request and one bounded answer, with a bearer credential: what the APIs
//! that don't stream have in common.

use super::http::{join_url, normalize_base_url};
use super::{ApiResponse, EndpointOverride, HeaderSnapshot, HttpClient, HttpClientConfig};
use crate::RequestAuth;
use crate::error::{ConfigurationError, DecodeError, LlmApiError, ProviderHttpError};
use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderValue};
use reqwest::{Method, RequestBuilder, StatusCode, Url};
use serde::de::DeserializeOwned;
use serde_json::Value;

/// Longest unreadable answer that a [`DecodeError`] keeps.
const MAX_RAW_BYTES: usize = 64 * 1024;

#[derive(Clone, Debug)]
pub(crate) struct BearerApi {
    api_kind: &'static str,
    http: HttpClient,
    base_url: Url,
    auth: Option<HeaderValue>,
}

/// The body of a successful answer.
pub(crate) struct Body {
    status: StatusCode,
    headers: HeaderSnapshot,
    bytes: Vec<u8>,
}

impl BearerApi {
    pub fn new(
        api_kind: &'static str,
        base_url: &str,
        api_key: Option<&str>,
        headers: HeaderMap,
        http: HttpClientConfig,
    ) -> Result<Self, LlmApiError> {
        Ok(Self {
            api_kind,
            http: HttpClient::with_headers(http, headers)?,
            base_url: normalize_base_url(base_url)?,
            auth: api_key.map(bearer).transpose()?,
        })
    }

    /// A POST to `path` of `endpoint`, or of the configured base URL. Fails before any
    /// I/O when there is no credential, unless the endpoint is explicitly anonymous.
    pub fn post(
        &self,
        path: &str,
        auth: Option<RequestAuth<'_>>,
        endpoint: Option<&EndpointOverride>,
    ) -> Result<RequestBuilder, LlmApiError> {
        let auth = match auth {
            Some(RequestAuth::None) if endpoint.is_some() => None,
            Some(RequestAuth::None) => {
                return Err(ConfigurationError::new(
                    "anonymous auth requires an explicit endpoint override",
                )
                .into());
            }
            Some(RequestAuth::ApiKey(token) | RequestAuth::Bearer(token)) => Some(bearer(token)?),
            Some(RequestAuth::ScopedBearer(scoped)) => {
                let target = endpoint.map_or(&self.base_url, EndpointOverride::base_url);
                Some(bearer(scoped.token_for(target)?)?)
            }
            None => Some(self.auth.clone().ok_or_else(|| {
                ConfigurationError::new(
                    "no API key configured for this client and no per-request auth provided",
                )
            })?),
        };
        let url = join_url(&self.base_url, path)?;
        let builder = self
            .http
            .request_with_endpoint(Method::POST, url, path, endpoint)?;
        Ok(match auth {
            Some(auth) => builder.header(AUTHORIZATION, auth),
            None => builder,
        })
    }

    /// Sends the request once and reads at most `max_bytes` of the answer.
    pub async fn send(
        &self,
        request: RequestBuilder,
        max_bytes: usize,
    ) -> Result<Body, LlmApiError> {
        let mut response = request
            .send()
            .await
            .map_err(|error| self.http.transport_error(error))?;
        let status = response.status();
        let headers = HeaderSnapshot::from_headermap(response.headers());
        let mut bytes = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|error| self.http.transport_error(error))?
        {
            if bytes.len().saturating_add(chunk.len()) > max_bytes {
                return Err(DecodeError::new(format!(
                    "the answer exceeds the limit of {max_bytes} bytes"
                ))
                .into());
            }
            bytes.extend_from_slice(&chunk);
        }
        if !status.is_success() {
            return Err(http_error(self.api_kind, status, headers, &bytes).into());
        }
        Ok(Body {
            status,
            headers,
            bytes,
        })
    }
}

impl Body {
    /// Only the fields of `T`. Leaves a large answer out of [`Body::response`]'s copies.
    pub fn parse<T: DeserializeOwned>(&self) -> Result<T, LlmApiError> {
        serde_json::from_slice(&self.bytes).map_err(|error| {
            let message = format!("the answer did not match the expected shape: {error}");
            if self.bytes.len() > MAX_RAW_BYTES {
                return DecodeError::new(message).into();
            }
            DecodeError::with_raw(message, String::from_utf8_lossy(&self.bytes)).into()
        })
    }

    pub fn response<T: DeserializeOwned>(self) -> Result<ApiResponse<T>, LlmApiError> {
        Ok(ApiResponse::new(
            self.parse()?,
            self.parse()?,
            self.status,
            self.headers,
        ))
    }
}

fn bearer(token: &str) -> Result<HeaderValue, LlmApiError> {
    let mut value = HeaderValue::from_str(&format!("Bearer {token}"))
        .map_err(|error| ConfigurationError::new(format!("invalid API key header: {error}")))?;
    value.set_sensitive(true);
    Ok(value)
}

fn http_error(
    api_kind: &str,
    status: StatusCode,
    headers: HeaderSnapshot,
    bytes: &[u8],
) -> ProviderHttpError {
    let body = String::from_utf8_lossy(bytes).into_owned();
    let raw_json = serde_json::from_str::<Value>(&body).ok();
    let field = |name: &str| {
        raw_json
            .as_ref()
            .and_then(|value| value.get("error")?.get(name)?.as_str())
            .map(str::to_owned)
    };
    let message = field("message").unwrap_or_else(|| body.clone());
    ProviderHttpError::new(api_kind, status, message.clone(), headers).with_provider_details(
        field("code"),
        field("type"),
        Some(message),
        raw_json.clone(),
        Some(body),
    )
}
