//! OpenAI provider-native API modules.

pub mod audio;
pub mod completions;
mod config;
pub mod decisions;
pub mod images;
pub mod model_facts;
pub mod responses;

/// Whether an error code an OpenAI-compatible API reports after a response
/// started names a failure the same request may retry: a rate limit, an
/// overload or a server failure, as their HTTP statuses are retried before
/// the response starts. Codes arrive as words (`server_error`), as HTTP
/// statuses, or as statuses written as strings.
pub fn is_transient_error_code(code: &serde_json::Value) -> bool {
    const TRANSIENT: &[&str] = &[
        "server_error",
        "internal_error",
        "internal_server_error",
        "rate_limit_exceeded",
        "rate_limit_error",
        "rate_limited",
        "too_many_requests",
        "overloaded",
        "overloaded_error",
        "server_overloaded",
        "service_unavailable",
        "timeout",
        "gateway_timeout",
    ];
    let status = match code {
        serde_json::Value::Number(number) => number.as_u64(),
        serde_json::Value::String(word) => match word.parse::<u64>() {
            Ok(status) => Some(status),
            Err(_) => return TRANSIENT.contains(&word.to_ascii_lowercase().as_str()),
        },
        _ => None,
    };
    status.is_some_and(|status| status == 408 || status == 429 || status >= 500)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn transient_codes_are_recognised_in_every_spelling() {
        for code in [
            json!(429),
            json!(502),
            json!("503"),
            json!("server_error"),
            json!("rate_limit_exceeded"),
            json!("Overloaded"),
        ] {
            assert!(is_transient_error_code(&code), "{code}");
        }
        for code in [
            json!(400),
            json!("401"),
            json!("invalid_request_error"),
            json!("context_length_exceeded"),
            json!(null),
        ] {
            assert!(!is_transient_error_code(&code), "{code}");
        }
    }
}
