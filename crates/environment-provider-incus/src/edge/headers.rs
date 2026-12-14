use axum::http::{HeaderMap, HeaderName, StatusCode, header};
use std::collections::HashSet;

use super::{PATH, TICKET};

/// Each leg owns its own framing and WebSocket handshake. Preserve repeated
/// end-to-end fields, including cookies, without interpreting their values.
pub(super) fn relay_headers(headers: &HeaderMap) -> Result<HeaderMap, StatusCode> {
    let mut connection = HashSet::new();
    for value in headers.get_all(header::CONNECTION) {
        for token in value.as_bytes().split(|b| *b == b',') {
            let token = token.trim_ascii();
            if !token.is_empty() {
                connection
                    .insert(HeaderName::from_bytes(token).map_err(|_| StatusCode::BAD_REQUEST)?);
            }
        }
    }
    let mut result = HeaderMap::new();
    for (name, value) in headers {
        let key = name.as_str();
        if connection.contains(name)
            || matches!(
                key,
                TICKET
                    | PATH
                    | "host"
                    | "connection"
                    | "upgrade"
                    | "transfer-encoding"
                    | "te"
                    | "trailer"
                    | "keep-alive"
                    | "proxy-connection"
                    | "proxy-authorization"
                    | "proxy-authenticate"
                    | "sec-websocket-key"
                    | "sec-websocket-version"
                    | "sec-websocket-accept"
                    | "sec-websocket-extensions"
            )
            || (key.contains('_') && key.replace('_', "-").starts_with("x-lightspeed-"))
        {
            continue;
        }
        result.append(name, value.clone());
    }
    Ok(result)
}
